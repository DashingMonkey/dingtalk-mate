mod rpc;
mod worker;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use dingtalk_mate_core::Service;
use serde_json::json;
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, Theme, WebviewWindow, WindowEvent,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    window::Color,
};

pub const WINDOW_STATE_EVENT: &str = "dingtalkmate://window-state";

/// 缓存上一次推送的窗口状态（bit0 = maximized，bit1 = fullScreen），避免拖拉边框时高频无效 IPC。
static LAST_WINDOW_STATE: AtomicU8 = AtomicU8::new(u8::MAX);

pub struct AppState {
    pub service: Arc<Service>,
    pub wakes: worker::WorkerWakes,
    pub tray_available: AtomicBool,
    pub tray_sync_running: AtomicBool,
    pub quitting: AtomicBool,
    pub saving_markdown: AtomicBool,
    pub recent_export_dirs: Mutex<Vec<PathBuf>>,
    pub clipboard: Mutex<Option<arboard::Clipboard>>,
}

impl AppState {
    pub fn record_export_dir(&self, dir: PathBuf) -> Option<PathBuf> {
        let canon = dir.canonicalize().ok()?;
        let mut guard = self
            .recent_export_dirs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.retain(|p| p != &canon);
        guard.push(canon.clone());
        if guard.len() > 16 {
            let excess = guard.len() - 16;
            guard.drain(0..excess);
        }
        Some(canon)
    }

    pub fn set_clipboard_text(&self, text: String) -> Result<(), String> {
        let mut guard = self.clipboard.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            *guard = Some(
                arboard::Clipboard::new().map_err(|e| format!("打开剪贴板失败：{e}"))?,
            );
        }
        if let Some(cb) = guard.as_mut()
            && let Err(first_err) = cb.set_text(text.clone())
        {
            // 剪贴板句柄失效时重建一次重试
            let mut fresh = arboard::Clipboard::new()
                .map_err(|e| format!("打开剪贴板失败（前次：{first_err}）：{e}"))?;
            fresh
                .set_text(text)
                .map_err(|e| format!("写入剪贴板失败：{e}"))?;
            *guard = Some(fresh);
        }
        Ok(())
    }
}

pub fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

pub fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

#[cfg(target_os = "macos")]
fn configure_macos_titlebar(win: &WebviewWindow) {
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSTitlebarSeparatorStyle, NSToolbar, NSWindow, NSWindowToolbarStyle};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Ok(ptr) = win.ns_window() else { return };
    if ptr.is_null() {
        return;
    }
    // 使用 AppKit 原生 UnifiedCompact 工具栏让系统托管红绿灯垂直居中与圆角同心度，
    // 避免 tao 的 trafficLightPosition 强改 NSTitlebarContainerView 高度导致偏移或挤压变形。
    let ns_window = unsafe { &*(ptr as *const NSWindow) };
    let toolbar = NSToolbar::init(NSToolbar::alloc(mtm));
    toolbar.setAllowsUserCustomization(false);
    toolbar.setAutosavesConfiguration(false);
    ns_window.setToolbar(Some(&toolbar));
    ns_window.setToolbarStyle(NSWindowToolbarStyle::UnifiedCompact);
    ns_window.setTitlebarSeparatorStyle(NSTitlebarSeparatorStyle::None);
}

#[cfg(not(target_os = "macos"))]
fn configure_macos_titlebar(_win: &WebviewWindow) {}

#[cfg(windows)]
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(
        hwnd: *mut core::ffi::c_void,
        attribute: u32,
        value: *const core::ffi::c_void,
        size: u32,
    ) -> i32;
}

#[cfg(windows)]
fn sync_windows_dwm(win: &WebviewWindow, dark: bool) {
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: u32 = 2;
    const DWMWA_BORDER_COLOR: u32 = 34;

    let Ok(hwnd) = win.hwnd() else { return };
    let corner: u32 = DWMWCP_ROUND;
    // Win32 COLORREF (0x00BBGGRR)：对齐 styles.css 的 --border（亮 #dde3e8 / 暗 #34343a）
    let border_color: u32 = if dark { 0x003a_3434 } else { 0x00e8_e3dd };
    unsafe {
        DwmSetWindowAttribute(
            hwnd.0,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::addr_of!(corner).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd.0,
            DWMWA_BORDER_COLOR,
            std::ptr::addr_of!(border_color).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn sync_windows_dwm(_win: &WebviewWindow, _dark: bool) {}

pub fn sync_native_window_appearance(win: &WebviewWindow, theme_pref: &str, dark: bool) {
    match theme_pref {
        "dark" => {
            if win.theme().ok() != Some(Theme::Dark) {
                let _ = win.set_theme(Some(Theme::Dark));
            }
        }
        "light" => {
            if win.theme().ok() != Some(Theme::Light) {
                let _ = win.set_theme(Some(Theme::Light));
            }
        }
        _ => {
            // 跟随系统时交还操作系统托管，避免覆写窗口外观导致 WebView 的 prefers-color-scheme 被锁死。
            let _ = win.set_theme(None);
        }
    }
    let bg = if dark {
        Color(24, 24, 26, 255)
    } else {
        Color(244, 246, 247, 255)
    };
    let _ = win.set_background_color(Some(bg));
    sync_windows_dwm(win, dark);
}

fn emit_window_state(win: &WebviewWindow) {
    let maximized = win.is_maximized().unwrap_or(false);
    let full_screen = win.is_fullscreen().unwrap_or(false);
    let bits = u8::from(maximized) | (u8::from(full_screen) << 1);
    if LAST_WINDOW_STATE.swap(bits, Ordering::AcqRel) == bits {
        return;
    }
    let _ = win.emit(
        WINDOW_STATE_EVENT,
        json!({
            "platform": node_platform(),
            "maximized": maximized,
            "fullScreen": full_screen,
        }),
    );
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn initiate_graceful_quit(app: AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        app.exit(0);
        return;
    };
    if state
        .quitting
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    state.wakes.signal_shutdown();
    let service = state.service.clone();
    let app_clone = app.clone();
    // 在后台阻塞线程等待在途轮询/快照释放并清理明文快照，再退出应用，既不阻塞 UI 线程也不残留明文库
    tauri::async_runtime::spawn(async move {
        let _ = tokio::task::spawn_blocking(move || service.shutdown()).await;
        app_clone.exit(0);
    });
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "tray_show", "显示主窗口", true, None::<&str>)?;
    let sync_item = MenuItem::with_id(app, "tray_sync", "立即同步钉钉", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "tray_quit", "退出 DingTalkMate", true, None::<&str>)?;

    let menu = Menu::with_items(app, &[&show_item, &sync_item, &sep, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("dingtalkmate-tray")
        .tooltip("DingTalkMate（钉钉搭子）— 钉钉只读监听运行中")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "tray_show" => show_main_window(app),
            "tray_sync" => {
                if let Some(state) = app.try_state::<AppState>() {
                    if state
                        .tray_sync_running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        return;
                    }
                    let svc = state.service.clone();
                    let wakes = state.wakes.clone();
                    let handle = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ =
                            tokio::task::spawn_blocking(move || svc.refresh_source_manual()).await;
                        if let Some(st) = handle.try_state::<AppState>() {
                            st.tray_sync_running.store(false, Ordering::Release);
                        }
                        wakes.wake_detect();
                        worker::emit_changed(&handle);
                    });
                }
            }
            "tray_quit" => {
                initiate_graceful_quit(app.clone());
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    let _tray = builder.build(app)?;
    Ok(())
}

pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .setup(|app| {
            let handle = app.handle().clone();
            let data_dir = std::env::var_os("DINGTALKMATE_DATA_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| app.path().app_data_dir().ok())
                .ok_or_else(|| "无法确定应用数据目录".to_string())?;
            let version = app.package_info().version.to_string();
            let service = Arc::new(Service::new(&data_dir, &version).map_err(|e| e.to_string())?);
            let wakes = worker::WorkerWakes::new();
            let theme_pref = service.current_settings().theme;
            let tray_ok = match setup_tray(app) {
                Ok(()) => true,
                Err(err) => {
                    eprintln!("[dingtalkmate] 初始化系统托盘失败：{err}");
                    false
                }
            };
            app.manage(AppState {
                service: service.clone(),
                wakes: wakes.clone(),
                tray_available: AtomicBool::new(tray_ok),
                tray_sync_running: AtomicBool::new(false),
                quitting: AtomicBool::new(false),
                saving_markdown: AtomicBool::new(false),
                recent_export_dirs: Mutex::new(Vec::new()),
                clipboard: Mutex::new(None),
            });
            worker::spawn(handle, service, wakes);
            if let Some(window) = app.get_webview_window("main") {
                configure_macos_titlebar(&window);
                let initial_dark = match theme_pref.as_str() {
                    "dark" => true,
                    "light" => false,
                    _ => window.theme().ok() == Some(Theme::Dark),
                };
                sync_native_window_appearance(&window, &theme_pref, initial_dark);
                let _ = window.show();
                let _ = window.set_focus();
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(win) = window.app_handle().get_webview_window(window.label()) {
                    emit_window_state(&win);
                }
            }
            WindowEvent::CloseRequested { api, .. } => {
                let app = window.app_handle();
                let hide_to_tray = app
                    .try_state::<AppState>()
                    .map(|s| {
                        s.tray_available.load(Ordering::Relaxed) && s.service.minimize_to_tray()
                    })
                    .unwrap_or(false);
                if hide_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![rpc::dingtalkmate_rpc])
        .build(tauri::generate_context!())
        .expect("error while building DingTalkMate");

    app.run(|app_handle, event| match event {
        RunEvent::Exit => {
            if let Some(state) = app_handle.try_state::<AppState>() {
                state.wakes.signal_shutdown();
                state.service.shutdown();
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } => {
            show_main_window(app_handle);
        }
        _ => {}
    });
}
