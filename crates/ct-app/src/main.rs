//! CilantroTab 桌面壳（Tauri 2，第三阶段）。
//!
//! 架构：单进程——Tauri 应用进程内以 tokio 任务起 ct-backend 的 axum
//! 服务（127.0.0.1:60606），WebView 加载该服务 serve 的现版页面（页面
//! 文件一字不改，仍由后端提供）。窗口层借鉴 Clash Verge 一类 Tauri
//! 应用的做法：无边框 + 页面自绘标题栏保留，窗口控制不走任何 JS 桥
//! 注入，改走后端 HTTP 内部端点 POST /api/internal/window（内部凭证），
//! 后端经注册进 AppState 的 WindowControl 实现回到本壳执行——页面能
//! 打开，标题栏按钮就能用，pywebview 时代「桥没注入按钮全死」的故障
//! 模式不复存在。
//!
//! 现版为 WebView2 打的补丁（进程外看守 / splash / 种子 EBWebView /
//! 边框层进程 / 6 秒看门狗 / hidden 建窗）全部删除；保留单实例、启动
//! 分段日志、致命错误弹窗。圆角不恢复边框层进程，由 wincl 模块按
//! 系统版本分流：Windows 11 走系统原生圆角 + 原生阴影；Windows 10
//! 关掉系统阴影（其 DWM 阴影与裁剪窗口不合拍，会画出粗灰边），只
//! 用 SetWindowRgn 圆角裁剪定形（内缩 1px，顺带削掉系统给无边框
//! 窗口画的三边深色边框线）；且 Win10 分支在建窗后摘掉主窗口的
//! WS_CAPTION|WS_THICKFRAME 样式改真无边框——最大化表面里不再
//! 存在边框环，最大化贴偏缝从结构上消失，缩放边改由命中测试补
//! （最大化缝第六层定案，原理与取证见 wincl 模块文档）；
//! 其他平台靠系统圆角。最大化时客户区
//! 的校正由 wincl 的窗口子类接管 WM_NCCALCSIZE：tao 的同名修正
//! 挂在 GetWindowPlacement 状态查询上、命中与时序有关，实测最大化
//! 会在左/上留下一条边框厚的缝，子类以 IsZoomed 判定直接写工作区。

// Windows 正式打包时不带控制台窗口（对齐现版 --windowed 打包形态）
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::DialogExt;

mod wincl;

/// 页面脚本运行前注入的垫片：定义与现版同名的 window.pywebview.api，
/// 实现全部转发到后端内部窗口端点。页面（现版 web/ 一字未改）据此
/// 显示标题栏并驱动窗口控制；拖动区（.pywebview-drag-region）在
/// WebView2 里没有 pywebview 的原生拖动支持，这里用 mousedown 监听
/// 补上（按下即通知壳 start_dragging，走系统拖动循环）。
const SHIM: &str = r##"
(function () {
  if (window.pywebview && window.pywebview.api) return;
  var tok = "";
  try {
    var m = /t=([0-9a-zA-Z]+)/.exec(location.hash || "");
    if (m) tok = m[1];
  } catch (e) {}
  var rawFetch = window.fetch ? window.fetch.bind(window) : null;
  function call(action, extra) {
    var body = { action: action };
    if (extra) { for (var k in extra) body[k] = extra[k]; }
    if (!rawFetch) return Promise.resolve({});
    return rawFetch("/api/internal/window", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-CT-Token": tok },
      body: JSON.stringify(body)
    }).then(function (r) { return r.json(); }).then(function (j) {
      return (j && j.data) || {};
    }).catch(function () { return {}; });
  }
  var api = {
    minimize: function () { call("minimize"); },
    toggle_maximize: function () { return call("toggle_maximize"); },
    close: function () { call("close"); },
    quit_app: function () { call("quit"); },
    theme_changed: function () { /* 无边框层：主题标记文件已随边框层一并删除，无事可做 */ },
    open_local_page: function (url) {
      return call("open_local_page", { url: url }).then(function (d) { return !!(d && d.opened); });
    },
    pick_save_path: function (name) {
      return call("pick_save_path", { default_name: name || "export.cttap" })
        .then(function (d) { return (d && d.path) || ""; });
    }
  };
  window.pywebview = { api: api };
  document.addEventListener("mousedown", function (e) {
    if (e.button !== 0) return;
    var t = e.target;
    if (!t || !t.closest) return;
    if (t.closest(".tb-btn")) return;
    if (t.closest(".pywebview-drag-region")) call("drag");
  }, true);
})();
"##;

/// 壳与窗口事件/退出流程共享的状态。
struct ShellShared {
    /// 页面已确认退出（或页面调了 close/quit）后置位，CloseRequested 放行。
    allow_close: Arc<AtomicBool>,
    /// 上次同步给页面的最大化状态（body.maximized 类），变化时才 eval。
    last_max: Arc<AtomicBool>,
    backend: Mutex<Option<Arc<ct_backend::server::AppState>>>,
    shutdown_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

fn sync_max_class(win: &tauri::WebviewWindow, maximized: bool) {
    // 对齐现版 _set_max_class：最大化时页面去掉圆角（贴满屏幕）
    let _ = win.eval(format!(
        "document.body.classList.toggle('maximized', {})",
        maximized
    ));
}

/// WindowControl 的 Tauri 实现：所有动作经 AppHandle 找主窗口执行。
struct TauriWindowControl {
    handle: AppHandle,
    shared: Arc<ShellShared>,
}

impl TauriWindowControl {
    fn win(&self) -> Option<tauri::WebviewWindow> {
        self.handle.get_webview_window("main")
    }
}

impl ct_backend::wctl::WindowControl for TauriWindowControl {
    fn minimize(&self) {
        if let Some(w) = self.win() {
            let _ = w.minimize();
        }
    }

    fn toggle_maximize(&self) -> bool {
        let Some(w) = self.win() else { return false };
        let now = if w.is_maximized().unwrap_or(false) {
            let _ = w.unmaximize();
            false
        } else {
            let _ = w.maximize();
            true
        };
        self.shared.last_max.store(now, Ordering::SeqCst);
        sync_max_class(&w, now);
        // 与页面方角类同一时机同步裁剪形状：最大化撤区域、还原重裁
        wincl::apply_with_max(&w, now);
        // 同一时机同步阴影实验状态（仅 Win10：最大化开、还原关）
        wincl::sync_shadow(&w, now);
        now
    }

    fn close(&self) {
        self.shared.allow_close.store(true, Ordering::SeqCst);
        if let Some(w) = self.win() {
            let _ = w.close();
        }
    }

    fn quit(&self) {
        // 页面确认流程已走完（现版 quit_app 语义）：放行关闭拦截再关窗，
        // 窗口关尽后应用退出，RunEvent::Exit 里做后端收尾。
        self.close();
    }

    fn start_dragging(&self) {
        if let Some(w) = self.win() {
            let _ = w.start_dragging();
        }
    }

    fn open_local_page(&self, url: &str) -> bool {
        // 地址白名单已在后端 server 层校验（仅 127.0.0.1 / localhost）
        open_system_browser(url)
    }

    fn pick_save_path(&self, default_name: &str) -> String {
        // 本方法跑在后端 HTTP 处理线程（非主线程），可用插件的阻塞式对话框
        let picked = self
            .handle
            .dialog()
            .file()
            .set_file_name(default_name)
            .add_filter("CilantroTab 环境包", &["cttap"])
            .blocking_save_file();
        match picked {
            Some(fp) => fp
                .into_path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            None => String::new(),
        }
    }
}

fn open_system_browser(url: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        // start 是 cmd 内建命令；URL 已过白名单（本机地址，无注入面）
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn().is_ok()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().is_ok()
    }
}

/// 致命错误（对齐现版 _fatal）：写 logs/cilantrotab-error.log + 原生弹窗。
fn fatal(msg: &str) -> ! {
    ct_backend::paths::ensure_dirs();
    let _ = std::fs::write(
        ct_backend::paths::logs_dir().join("cilantrotab-error.log"),
        format!("CilantroTab 启动失败：{}\n", msg),
    );
    eprintln!("CilantroTab 启动失败：{}", msg);
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("CilantroTab")
        .set_description(format!(
            "CilantroTab 启动失败，详情见数据目录 logs\\cilantrotab-error.log\n\n{}",
            msg
        ))
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    std::process::exit(1);
}

fn parse_port() -> u16 {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == "--port" && i + 1 < args.len() {
            return args[i + 1].parse().unwrap_or(60606);
        }
        if let Some(v) = a.strip_prefix("--port=") {
            return v.parse().unwrap_or(60606);
        }
        i += 1;
    }
    60606
}

fn main() {
    let port = parse_port();
    let shared = Arc::new(ShellShared {
        allow_close: Arc::new(AtomicBool::new(false)),
        last_max: Arc::new(AtomicBool::new(false)),
        backend: Mutex::new(None),
        shutdown_tx: Mutex::new(None),
    });
    let shared_setup = shared.clone();
    let shared_event = shared.clone();

    let app = tauri::Builder::default()
        // 单实例必须第一个注册：第二实例把已有主窗口提至前台后自行退出
        // （对齐规格第 230 条；插件本身的失败不挡首实例启动）
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(move |window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                // 对齐现版 _on_closing：系统关闭（Alt+F4 等）一律先拦下，
                // 让页面走自己的退出确认；页面确认后调 quit 端点放行。
                if shared_event.allow_close.load(Ordering::SeqCst) {
                    return;
                }
                api.prevent_close();
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    let _ = w.eval("window.ctRequestClose && window.ctRequestClose()");
                }
            }
            WindowEvent::Resized(_) => {
                // 系统路径的最大化/还原（如拖到屏幕顶边）也要同步页面方角类
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    let m = w.is_maximized().unwrap_or(false);
                    if m != shared_event.last_max.swap(m, Ordering::SeqCst) {
                        sync_max_class(&w, m);
                        // 系统路径（双击标题栏/Win+↑/拖拽吸附）的最大化
                        // 状态变化也在这里统一同步阴影实验状态；按钮
                        // 路径已在 toggle_maximize 同步过，last_max 已
                        // 更新，这里的分支不会重复触发。
                        wincl::sync_shadow(&w, m);
                    }
                    // 尺寸/最大化一变就按现尺寸重裁圆角区域
                    wincl::apply(&w);
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                // DPI/缩放变化：半径按新 scale 现算重裁
                if let Some(w) = window.app_handle().get_webview_window("main") {
                    wincl::apply(&w);
                }
            }
            _ => {}
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            // 后端同进程准备：建目录/补凭证 → 注册窗口控制 → 起服务
            let st = ct_backend::prepare(port);
            let internal = ct_backend::settings::load_api_settings().internal;
            st.set_window_control(Arc::new(TauriWindowControl {
                handle: handle.clone(),
                shared: shared_setup.clone(),
            }));
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            *shared_setup.shutdown_tx.lock().unwrap() = Some(tx);
            *shared_setup.backend.lock().unwrap() = Some(st.clone());
            tauri::async_runtime::spawn(async move {
                let res = ct_backend::serve(st, async move {
                    let _ = rx.await;
                })
                .await;
                if let Err(e) = res {
                    // 端口被占等致命错误：落日志 + 弹窗 + 退出（不静默假死）
                    fatal(&format!("本地服务启动失败：{}", e));
                }
            });
            // 主窗口：无边框 + 页面自绘标题栏；内部凭证经 URL fragment
            // 注入页面（与现版一致，fragment 不发往服务端）
            let url = format!("http://127.0.0.1:{}/#t={}", port, internal);
            let parsed: tauri::Url = url.parse().expect("窗口 URL 合法");
            // Windows 建窗先关阴影（让 Win10 的窗口从一开始就生在最终
            // 状态：无阴影环、客户区即整窗，裁剪几何与所见一致）；
            // Win11 由 wincl::init 在建窗后恢复原生阴影。非 Windows
            // 传 true 即 Tauri 默认值，行为不变。
            let builder_shadow = !cfg!(target_os = "windows");
            let mut wb = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(parsed))
                .title("CilantroTab")
                .inner_size(1280.0, 820.0)
                .min_inner_size(980.0, 600.0);
            // macOS 用系统原生红绿灯（左上）+ Overlay 标题栏；
            // Windows/Linux 维持无边框 + 页面自绘标题栏。
            #[cfg(target_os = "macos")]
            {
                wb = wb
                    .decorations(true)
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }
            #[cfg(not(target_os = "macos"))]
            {
                wb = wb.decorations(false);
            }
            wb
                .shadow(builder_shadow)
                .initialization_script(SHIM)
                .on_page_load(|_win, payload| {
                    if matches!(payload.event(), PageLoadEvent::Finished) {
                        ct_backend::paths::slog("app-window: loaded");
                    }
                })
                .build()?;
            // 建窗后做一次外观初始化：Win11 恢复原生阴影，Win10 裁一次
            // 圆角；之后靠 Resized/ScaleFactorChanged 跟随
            if let Some(w) = handle.get_webview_window("main") {
                wincl::init(&w);
            }
            ct_backend::paths::slog("app-window: window created");
            Ok(())
        })
        .build(tauri::generate_context!());

    let app = match app {
        Ok(a) => a,
        Err(e) => fatal(&e.to_string()),
    };
    let shared_run = shared.clone();
    app.run(move |_handle, event| {
        if let RunEvent::Exit = event {
            // 退出收尾（对齐现版 _run_app_window 的 finally）：
            // 先通知服务优雅退出，再停全部运行中环境
            ct_backend::paths::slog("app-window: exit");
            if let Some(tx) = shared_run.shutdown_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(st) = shared_run.backend.lock().unwrap().as_ref() {
                ct_backend::cleanup(st);
            }
        }
    });
}
