//! CilantroTab Rust 后端：与现版 Python 服务行为对齐的本地 HTTP 服务。
//! 数据目录与现版完全兼容（taps.json / tap-seq.json / labels.json /
//! api_settings.json / proxy_exits.json）。
//!
//! 两种运行方式共用同一套 prepare/serve：
//! - 独立二进制（ct-backend）：main.rs 解析 --port 后调 run()；
//! - 桌面壳（ct-app / Tauri，第三阶段）：同进程内 prepare() → 注册
//!   窗口控制实现 → serve() 起服务，退出时 cleanup() 收尾。

pub mod cdp;
pub mod dlutil;
pub mod health;
pub mod kernel;
pub mod launcher;
pub mod paths;
pub mod persona;
pub mod procutil;
pub mod proxy;
pub mod proxycache;
pub mod server;
pub mod settings;
pub mod singboxmgr;
pub mod store;
pub mod sysinfo;
pub mod transfer;
pub mod updates;
pub mod util;
pub mod wctl;

use std::sync::Arc;

/// 准备运行状态：建数据目录、补齐 API 凭证、组装 AppState。
/// 凭证文件异常不挡启动（与现版 App 初始化一致）。
pub fn prepare(port: u16) -> Arc<server::AppState> {
    paths::ensure_dirs();
    // 清理无主环境档案目录（旧版删除未清/删除时文件占用残留）。
    // 此时本进程尚无环境在跑；失败不阻断启动。
    let _ = std::panic::catch_unwind(|| {
        store::cleanup_orphan_tap_dirs();
    });
    let _ = std::panic::catch_unwind(|| {
        settings::ensure_api_settings();
    });
    server::new_state(port)
}

/// 在已准备的状态上起服务：拉起后台三线程（出口补测 / persona 巡检 /
/// 更新检测，与现版一致）后绑定 127.0.0.1:<port> 提供服务；
/// shutdown future 完成时优雅退出（壳退出流程用）。
pub async fn serve(
    st: Arc<server::AppState>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    paths::slog("app-window: serve begin");
    server::start_background(&st);
    let port = st.port;
    let app = server::build_router(st);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    paths::slog("app-window: serve ok");
    eprintln!("ct-backend listening on http://127.0.0.1:{}", port);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// 退出收尾：停掉全部运行中环境（对齐现版 _run_app_window 的 finally）。
pub fn cleanup(st: &server::AppState) {
    st.launcher.stop_all();
}

/// 独立二进制入口：准备 + 起服务（永不主动 shutdown，进程信号退出）。
pub async fn run(port: u16) -> Result<(), Box<dyn std::error::Error>> {
    let st = prepare(port);
    serve(st, std::future::pending()).await
}
