//! AI Free Router — gpui_kit 原生 UI。
//! 模块划分：
//! - backend   : 全部业务命令
//! - platform  : 平台元数据与嵌入图标
//! - i18n      : 双语文案（平移自 ui/i18n.js）
//! - app       : 根视图 + 导航 + 六个页面（首页/账号/签到/统计/路由/设置）
//! - tray      : Windows 右下角托盘图标（关闭时「后台运行」用）

// 纯 GUI 程序：不要附带控制台窗口（否则启动时会闪一个黑框）。
// 诊断信息统一写 credit-ui-panic.log，不依赖 stdout/stderr。
#![windows_subsystem = "windows"]

mod app;
mod backend;
mod i18n;
mod login_window;
mod platform;
mod theme;
mod tray;

fn main() {
    install_panic_hook();

    // macOS：AppKit 的 NSApplication/事件循环**必须**在主线程创建。
    // 旧实现把整个 UI 循环丢进子线程（为 Windows 的大栈准备），
    // 在 macOS 上会立刻 panic："Mac platform not created on main thread"，
    // 表现为双击应用无反应/闪退——这是打包后无法运行的根因。
    // 主线程栈大小改用链接参数提升（见 crates/credit-ui/build.rs 的 -Wl,-stack_size）。
    #[cfg(target_os = "macos")]
    run_app();

    // Windows：允许非主线程拥有窗口；gpui 的递归布局在默认 1MB 栈上会溢出，
    // 用 64MB 栈的专用线程跑整个 UI 循环。
    // Linux：X11/Wayland 同样支持在子线程建窗，保持同一策略。
    #[cfg(not(target_os = "macos"))]
    {
        let ui = std::thread::Builder::new()
            .name("credit-ui-main".into())
            .stack_size(64 * 1024 * 1024)
            .spawn(run_app)
            .expect("failed to spawn UI thread");
        let _ = ui.join();
    }
}

/// panic 日志（崩溃排查）：带 backtrace，同时写 stderr。
///
/// 主日志必须落在**用户可写目录**：从 Finder 启动时 cwd 是 `/`，
/// 旧实现写工作目录 + `C:/temp`，macOS/Linux 上全部静默失败，崩溃无迹可查。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let bt = format!("{:?}", backtrace::Backtrace::new());
        let log = format!("[PANIC] {info}\ncontext: credit-ui gpui_kit\nbacktrace:\n{bt}");
        eprintln!("{log}");
        let _ = std::fs::write(panic_log_path(), &log);
        // 兼容旧路径：工作目录（从终端启动时可用）
        let _ = std::fs::write("credit-ui-panic.log", &log);
        #[cfg(windows)]
        let _ = std::fs::write("C:/temp/credit-ui-panic.log", &log);
    }));
}

/// 当前平台的 panic 日志路径（目录不存在时自动创建）
fn panic_log_path() -> std::path::PathBuf {
    use std::path::PathBuf;
    let dir = if cfg!(windows) {
        std::env::temp_dir()
    } else if cfg!(target_os = "macos") {
        // ~/Library/Logs/credit-ui-panic.log
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library").join("Logs"))
            .unwrap_or_else(std::env::temp_dir)
    } else {
        // $XDG_STATE_HOME/credit-ui-panic.log，缺省 ~/.local/state
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
                    .unwrap_or_else(std::env::temp_dir)
            })
    };
    let _ = std::fs::create_dir_all(&dir);
    dir.join("credit-ui-panic.log")
}

fn run_app() {
    gpui_kit::application()
        .with_assets(platform::AppAssets)
        .run(|cx| {
            gpui_kit::init(cx);
            // 覆盖设计稿配色（#6862ed 主色、浅色背景等）
            theme::apply(cx);
            // 恢复用户保存的主题模式（system/light/dark）
            {
                use gpui_kit::component::ThemeMode;
                // 保存的设置：system / light / dark；system 跟随 Windows 个性化开关
                let saved = credit_core::db::Store::open_default()
                    .ok()
                    .and_then(|st| st.get_setting("theme", "system").ok())
                    .unwrap_or_else(|| "system".into());
                let mode = if theme::resolve_dark(&saved) { ThemeMode::Dark } else { ThemeMode::Light };
                gpui_kit::component::Theme::update(cx, |t| { t.mode = mode; });
                theme::apply(cx);
            }

            // 后台服务：模型网关 + 自动签到调度（独立 tokio runtime 线程）
            backend::spawn_gateway();
            backend::spawn_auto_tick();

            // 窗口尺寸：560×680，最小 360×420，居中
            // 标题栏选项：macOS 上使用原生交通灯（左上角 红/黄/绿），
            // 12px 按钮放在 42px 高的自绘标题栏里垂直居中（y = (42-12)/2 = 15）；
            // Windows / Linux 保持默认，自绘的最小化/关闭按钮在右侧。
            let titlebar = {
                let tb = gpui_kit::component::TitleBar::title_bar_options();
                #[cfg(target_os = "macos")]
                let tb = gpui_kit::TitlebarOptions {
                    traffic_light_position: Some(gpui_kit::point(
                        gpui_kit::px(9.0),
                        gpui_kit::px(app::MAC_TRAFFIC_LIGHT_Y),
                    )),
                    ..tb
                };
                tb
            };
            let opts = gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::centered(
                    None,
                    gpui_kit::size(gpui_kit::px(560.), gpui_kit::px(680.)),
                    cx,
                ))),
                titlebar: Some(titlebar),
                app_owns_titlebar_drag: true,
                window_min_size: Some(gpui_kit::size(gpui_kit::px(360.), gpui_kit::px(420.))),
                ..Default::default()
            };
            gpui_kit::open_window(opts, cx, |window, cx| {
                // Windows：
                // 1) 去掉 WS_MAXIMIZEBOX —— 双击标题栏 / Alt+Space / Win+↑ 不再最大化（全屏）；
                // 2) 建右下角托盘图标 —— 关闭窗口时可选「后台运行」收进托盘。
                #[cfg(windows)]
                if let Some(hwnd) = main_window_hwnd(window) {
                    disable_maximize_box(hwnd);
                    tray::init(hwnd, "AI Free Router");
                }
                gpui_kit::AppContext::new(cx, |cx| app::AppView::new(window, cx))
            })
            .expect("failed to open main window");

            // 启动即激活到前台：macOS 从 Finder/终端拉起时默认不抢焦点，
            // 不激活的话窗口会停在其它应用后面，看起来像"没启动"。
            cx.activate(true);
        });
}

/// 取 gpui 主窗口的原生 HWND（Windows）。
#[cfg(windows)]
fn main_window_hwnd(window: &mut gpui_kit::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(&*window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// 去掉主窗口的 `WS_MAXIMIZEBOX` 样式位（Windows）。
///
/// gpui 建窗时只要 `is_resizable=true` 就会加 `WS_THICKFRAME | WS_MAXIMIZEBOX`，
/// 于是双击标题栏（hit-test = HTCAPTION）会触发 DefWindowProc 的默认「最大化/还原」，
/// 看上去像全屏。去掉 MAXIMIZEBOX 之后：双击标题栏、Alt+Space 菜单里的「最大化」、
/// Win+↑、拖到屏幕顶端自动最大化全部失效；`WS_THICKFRAME` 保留，拖边缩放不受影响。
#[cfg(windows)]
fn disable_maximize_box(hwnd: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_STYLE, GetWindowLongPtrW, SetWindowLongPtrW, WS_MAXIMIZEBOX,
    };

    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        if style & (WS_MAXIMIZEBOX.0 as isize) != 0 {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_MAXIMIZEBOX.0 as isize));
        }
    }
}
