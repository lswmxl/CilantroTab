//! 路径解析：数据目录、资源目录、sing-box 二进制位置。
//! 规则与现版 paths.py 对齐（数据目录部分）；差异点：Rust 版是编译型二进制，
//! 恒按「打包版」规则解析（portable.txt / 平台默认目录），没有源码运行分支；
//! 资源目录（web/、kernel.json、persona_catalog.json）解析顺序为
//! 环境变量 CILANTROTAB_RESOURCE_DIR → exe 同目录。

use std::path::PathBuf;

pub const APP_NAME: &str = "CilantroTab";

pub fn platform_key() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// 内核清单（kernel.json platforms）选择键：macOS 按架构分
/// macos-arm64 / macos-x64（两架构内核包不通用），其余平台与
/// platform_key 一致。注意与 platform_key 分工不同——后者是
/// 「宿主机系统」语义（模拟系统推荐、sing-box 资产、exe 名），
/// 在 Mac 上恒为 "macos"，不能拿清单键去对模拟系统选项。
pub fn kernel_platform_key() -> &'static str {
    kernel_platform_key_for(platform_key(), std::env::consts::ARCH)
}

pub fn kernel_platform_key_for(os: &str, arch: &str) -> &'static str {
    match os {
        "macos" => match arch {
            "aarch64" | "arm64" => "macos-arm64",
            _ => "macos-x64",
        },
        "windows" => "windows",
        _ => "linux",
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 资源目录（随程序分发的只读资源：web/、kernel.json、persona_catalog.json）。
pub fn resource_dir() -> PathBuf {
    let v = std::env::var("CILANTROTAB_RESOURCE_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !v.is_empty() {
        return PathBuf::from(v);
    }
    let dir = exe_dir();
    // macOS .app：Tauri 把 bundle resources 放在 Contents/Resources，
    // exe 在 Contents/MacOS；exe 同目录没有 kernel.json 时回退到 ../Resources。
    if !dir.join("kernel.json").exists() {
        if let Some(res) = dir.parent().map(|p| p.join("Resources")) {
            if res.join("kernel.json").exists() {
                return res;
            }
        }
    }
    dir
}

fn portable_dir() -> Option<PathBuf> {
    let dir = exe_dir();
    if dir.join("portable.txt").exists() {
        return Some(dir.join("data"));
    }
    // macOS .app 结构：<目录>/CilantroTab.app/Contents/MacOS/<exe>
    if cfg!(target_os = "macos")
        && dir.file_name().map(|n| n == "MacOS").unwrap_or(false)
        && dir
            .parent()
            .map(|p| p.file_name().map(|n| n == "Contents").unwrap_or(false))
            .unwrap_or(false)
    {
        if let Some(bundle_parent) = dir.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            if bundle_parent.join("portable.txt").exists() {
                return Some(bundle_parent.join("data"));
            }
        }
    }
    None
}

/// 数据目录：CILANTROTAB_HOME 优先 → portable → 平台默认。
pub fn app_home() -> PathBuf {
    let v = std::env::var("CILANTROTAB_HOME")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !v.is_empty() {
        return expand_user(&v);
    }
    if let Some(p) = portable_dir() {
        return p;
    }
    let home = dirs_home();
    if cfg!(target_os = "windows") {
        let base = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        base.join(APP_NAME)
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support").join(APP_NAME)
    } else {
        let xdg = std::env::var("XDG_DATA_HOME")
            .unwrap_or_default()
            .trim()
            .to_string();
        let base = if xdg.is_empty() {
            home.join(".local").join("share")
        } else {
            PathBuf::from(xdg)
        };
        base.join(APP_NAME)
    }
}

fn dirs_home() -> PathBuf {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn expand_user(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return dirs_home().join(rest);
    }
    PathBuf::from(p)
}

pub fn kernels_dir() -> PathBuf {
    app_home().join("kernels")
}

pub fn taps_dir() -> PathBuf {
    app_home().join("taps")
}

pub fn run_dir() -> PathBuf {
    app_home().join("run")
}

pub fn logs_dir() -> PathBuf {
    app_home().join("logs")
}

/// 分段启动日志（对齐现版 main.py 的 _slog）：带本地时间戳追加到
/// logs/startup.log；启动卡住时看最后一行停在哪一步。失败静默不挡启动。
pub fn slog(msg: &str) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ensure_dirs();
        let line = format!("{} {}\n", crate::util::now_str(), msg);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs_dir().join("startup.log"))
        {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }
    }));
}

pub fn store_file() -> PathBuf {
    app_home().join("taps.json")
}

pub fn legacy_store_file() -> PathBuf {
    app_home().join("envs.json")
}

pub fn mirrors_file() -> PathBuf {
    app_home().join("mirrors.json")
}

pub fn ensure_dirs() {
    for d in [app_home(), kernels_dir(), taps_dir(), run_dir(), logs_dir()] {
        let _ = std::fs::create_dir_all(d);
    }
}

/// sing-box 查找顺序：CILANTROTAB_SINGBOX → 数据目录 bin/ → 资源目录 bin/
/// → exe 同级 bin/ → 系统 PATH。
pub fn singbox_bin() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let env_v = std::env::var("CILANTROTAB_SINGBOX")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !env_v.is_empty() {
        candidates.push(PathBuf::from(env_v));
    }
    let names: [&str; 2] = if cfg!(target_os = "windows") {
        ["sing-box.exe", "sing-box"]
    } else {
        ["sing-box", "sing-box.exe"]
    };
    for name in names {
        candidates.push(app_home().join("bin").join(name));
        candidates.push(resource_dir().join("bin").join(name));
        candidates.push(exe_dir().join("bin").join(name));
    }
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let c = dir.join(name);
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_key_splits_macos_by_arch_only() {
        assert_eq!(kernel_platform_key_for("macos", "aarch64"), "macos-arm64");
        assert_eq!(kernel_platform_key_for("macos", "arm64"), "macos-arm64");
        assert_eq!(kernel_platform_key_for("macos", "x86_64"), "macos-x64");
        // 非 Mac 保持原键，不分架构。
        assert_eq!(kernel_platform_key_for("windows", "x86_64"), "windows");
        assert_eq!(kernel_platform_key_for("windows", "aarch64"), "windows");
        assert_eq!(kernel_platform_key_for("linux", "x86_64"), "linux");
        assert_eq!(kernel_platform_key_for("linux", "aarch64"), "linux");
        // 本机：清单键与宿主机键只在 macOS 上不同。
        if platform_key() == "macos" {
            assert!(kernel_platform_key().starts_with("macos-"));
        } else {
            assert_eq!(kernel_platform_key(), platform_key());
        }
    }
}
