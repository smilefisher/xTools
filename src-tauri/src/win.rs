//! 面板窗口：预热、定位到光标所在屏、抢焦点。
//!
//! 关键约束：窗口在启动时就创建好并隐藏，唤起时只做「显示 + 定位 + 抢焦点」，
//! 绝不重建窗口或重新加载 WebView —— 这是首帧延迟能压到几十毫秒的前提。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, Position, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

use crate::MAIN_LABEL;

const WINDOW_WIDTH: f64 = 720.0;
const WINDOW_HEIGHT: f64 = 460.0;

/// 手动建窗而不是走 tauri.conf 的窗口声明：为了指定 WebView2 数据目录，
/// 并保证「隐藏创建 + 之后只显示」的预热路径。
pub fn create_main_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("xtools")
        .join("WebView2");
    if let Err(err) = std::fs::create_dir_all(&data_dir) {
        eprintln!("[boot] 创建 WebView2 数据目录失败：{err}");
    }

    WebviewWindowBuilder::new(app, MAIN_LABEL, WebviewUrl::App("index.html".into()))
        .title("xTools")
        .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .shadow(false)
        .center()
        .data_directory(data_dir)
        .on_page_load(|_webview, payload| {
            eprintln!("[boot] page load {:?} {}", payload.event(), payload.url());
        })
        .build()
}

static AUTOHIDE_OFF: AtomicBool = AtomicBool::new(false);
/// 最近一次显示的时间戳（epoch ms）：用来给「刚弹出」加失焦宽限期
static SHOWN_AT_MS: AtomicU64 = AtomicU64::new(0);
/// 这次显示之后，窗口是否真的拿到过焦点。
/// 键盘钩子触发时进程没有前台权限，窗口可能一次都没拿到焦点，
/// 此时收到的失焦事件不能当成「用户点走了」。
static FOCUSED_ONCE: AtomicBool = AtomicBool::new(false);

pub fn autohide_disabled() -> bool {
    AUTOHIDE_OFF.load(Ordering::Relaxed)
}

pub fn set_autohide_disabled(v: bool) {
    AUTOHIDE_OFF.store(v, Ordering::Relaxed);
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 立即隐藏窗口（Win32 直调，不经过 Tauri 的主线程投递）。
///
/// 截图流程跑在主线程上，`window.hide()` 的投递会排在后面执行，
/// 导致「以为隐藏了、其实还在屏幕上」。这里直接 ShowWindow 保证当场生效。
#[cfg(windows)]
pub fn hide_now(window: &WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    if let Ok(hwnd) = window.hwnd() {
        let handle = HWND(hwnd.0 as *mut core::ffi::c_void);
        unsafe {
            let _ = ShowWindow(handle, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
pub fn hide_now(_window: &WebviewWindow) {}

/// 立即显示窗口（Win32 直调）。
/// 与 `hide_now` 配套：绕过 Tauri 的可见性缓存，否则隐藏后再 `show()` 会被当成空操作。
#[cfg(windows)]
pub fn show_now(window: &WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOW};

    if let Ok(hwnd) = window.hwnd() {
        let handle = HWND(hwnd.0 as *mut core::ffi::c_void);
        unsafe {
            let _ = ShowWindow(handle, SW_SHOW);
        }
    }
}

#[cfg(not(windows))]
pub fn show_now(_window: &WebviewWindow) {}

/// 等待桌面合成把当前帧刷完，避免抓到「刚隐藏但还没重绘」的画面。
#[cfg(windows)]
pub fn flush_composition() {
    use windows::Win32::Graphics::Dwm::DwmFlush;
    unsafe {
        let _ = DwmFlush();
    }
}

#[cfg(not(windows))]
pub fn flush_composition() {}

/// 用 Win32 查询窗口是否真的还显示在屏幕上。
/// `WebviewWindow::is_visible()` 读的是 Tauri 自己的状态，`hide()` 只是投递到
/// 主线程执行，紧接着查询会得到「已隐藏」的假象 —— 截图时不能靠它判断。
#[cfg(windows)]
pub fn really_visible(window: &WebviewWindow) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    match window.hwnd() {
        Ok(hwnd) => unsafe {
            IsWindowVisible(HWND(hwnd.0 as *mut core::ffi::c_void)).as_bool()
        },
        Err(_) => false,
    }
}

#[cfg(not(windows))]
pub fn really_visible(_window: &WebviewWindow) -> bool {
    false
}

pub fn mark_focused() {
    FOCUSED_ONCE.store(true, Ordering::Relaxed);
}

pub fn clear_focused() {
    FOCUSED_ONCE.store(false, Ordering::Relaxed);
}

pub fn focused_once() -> bool {
    FOCUSED_ONCE.load(Ordering::Relaxed)
}

/// 距离上次显示过了多少毫秒（没显示过返回 u64::MAX）
pub fn shown_ago_ms() -> u64 {
    let shown = SHOWN_AT_MS.load(Ordering::Relaxed);
    if shown == 0 {
        return u64::MAX;
    }
    now_ms().saturating_sub(shown)
}

/// 面板是否在 `within_ms` 毫秒内刚显示过。
pub fn shown_within(within_ms: u64) -> bool {
    let shown = SHOWN_AT_MS.load(Ordering::Relaxed);
    shown != 0 && now_ms().saturating_sub(shown) < within_ms
}

/// 热键 / 托盘点击的统一入口：可见就收起，不可见就唤起。
pub fn toggle_palette(app: &AppHandle) {
    let Some(win) = app.get_webview_window(MAIN_LABEL) else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        let _ = win.hide();
    } else {
        show_palette(app);
    }
}

pub fn hide_palette(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(MAIN_LABEL) {
        let _ = win.hide();
    }
}

pub fn show_palette(app: &AppHandle) {
    let Some(win) = app.get_webview_window(MAIN_LABEL) else {
        return;
    };

    // 先定位再显示，避免「在旧位置闪一下再跳过来」
    place_on_cursor_monitor(app, &win);
    clear_focused();
    let _ = win.show();
    let _ = win.set_focus();
    force_foreground(&win);
    SHOWN_AT_MS.store(now_ms(), Ordering::Relaxed);

    // 抢焦点在部分场景会失败（后台进程/其它窗口正在前台），补两次重试
    let retry = win.clone();
    std::thread::spawn(move || {
        for delay in [60u64, 160] {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if retry.is_visible().unwrap_or(false) {
                let _ = retry.set_focus();
                force_foreground(&retry);
            }
        }
    });

    crate::bench::mark_shown();
    let _ = win.emit("palette:shown", ());
    if crate::debug_on() {
        eprintln!("[win] palette shown");
    }
}

/// 光标所在显示器上居中偏上，跟随用户当前工作的屏幕。
fn place_on_cursor_monitor(app: &AppHandle, win: &WebviewWindow) {
    let Ok(cursor) = app.cursor_position() else {
        return;
    };
    let Ok(Some(monitor)) = app.monitor_from_point(cursor.x, cursor.y) else {
        return;
    };
    let size = win
        .outer_size()
        .unwrap_or(tauri::PhysicalSize::new(720, 460));
    let origin = monitor.position();
    let screen = monitor.size();

    let x = origin.x + ((screen.width as i32 - size.width as i32) / 2).max(0);
    let y = origin.y + (screen.height as f64 * 0.16) as i32;

    let _ = win.set_position(Position::Physical(PhysicalPosition::new(x, y)));
}

/// Windows 上 `SetForegroundWindow` 会被前台锁挡住，用 AttachThreadInput 临时并入前台线程。
#[cfg(windows)]
pub(crate) fn force_foreground(win: &WebviewWindow) {
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };

    let Ok(raw) = win.hwnd().map(|h| h.0 as isize) else {
        return;
    };
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut c_void);

    unsafe {
        let foreground = GetForegroundWindow();

        // 前台锁：Windows 不允许后台进程直接抢焦点。
        // 模拟一次 ALT 抬起，让系统把「最近输入」算到本进程头上，随后
        // SetForegroundWindow 才会被接受（启动器普遍用的做法）。
        if foreground != hwnd {
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                keybd_event, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_MENU,
            };
            keybd_event(VK_MENU.0 as u8, 0, KEYEVENTF_EXTENDEDKEY, 0);
            keybd_event(
                VK_MENU.0 as u8,
                0,
                KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP,
                0,
            );
            std::thread::sleep(std::time::Duration::from_millis(12));
        }
        let fg_thread = GetWindowThreadProcessId(foreground, None);
        let cur_thread = GetCurrentThreadId();
        let mut attached = false;
        if fg_thread != 0 && fg_thread != cur_thread {
            attached = AttachThreadInput(cur_thread, fg_thread, true).as_bool();
        }
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        // 键盘钩子触发的场景下 SetForegroundWindow 常被前台锁拒绝，
        // SwitchToThisWindow 是很多启动器用的兜底
        let _ = windows::Win32::UI::WindowsAndMessaging::SwitchToThisWindow(hwnd, true);
        if attached {
            let _ = AttachThreadInput(cur_thread, fg_thread, false);
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn force_foreground(_win: &WebviewWindow) {}
