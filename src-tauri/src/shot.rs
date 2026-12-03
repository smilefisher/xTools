//! 截图覆盖窗与贴图。
//!
//! 流程：热键 → 在光标所在屏铺一个全屏半透明覆盖窗 → 前端拖选 →
//! 回车复制（Rust 侧隐藏窗口后抓屏、写剪贴板）/ Ctrl+回车贴图。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, Size, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder};

use crate::capture;

pub const SHOT_LABEL: &str = "shot";

static PINS: OnceLock<Mutex<HashMap<u32, Vec<u8>>>> = OnceLock::new();
/// 每张贴图的原始像素尺寸，缩放的基准（避免连乘累积误差）
static PIN_BASE: OnceLock<Mutex<HashMap<u32, (u32, u32)>>> = OnceLock::new();

fn pin_base() -> &'static Mutex<HashMap<u32, (u32, u32)>> {
    PIN_BASE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pin_base_size(id: u32) -> Option<(u32, u32)> {
    pin_base().lock().ok()?.get(&id).copied()
}
/// 前端把背景图画好了没有。显示覆盖层前要等它为 true，否则会闪一帧空白。
static READY: AtomicBool = AtomicBool::new(false);
static LAST_RECT: OnceLock<Mutex<Option<(i32, i32, u32, u32)>>> = OnceLock::new();
/// 唤起时先抓的冻结帧：提交时从它裁剪，保证不把覆盖层遮罩一起截进去
static FROZEN: OnceLock<Mutex<Option<capture::Frame>>> = OnceLock::new();
static PIN_SEQ: AtomicU32 = AtomicU32::new(1);

/// 供放大镜/取色读取当前冻结帧
pub fn frozen_frame() -> &'static Mutex<Option<capture::Frame>> {
    frozen()
}

/// 为了抓帧临时隐藏的自家窗口（JSON/设置），抓完要恢复
static HIDDEN_FOR_CAPTURE: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn hidden_for_capture() -> &'static Mutex<Vec<String>> {
    HIDDEN_FOR_CAPTURE.get_or_init(|| Mutex::new(Vec::new()))
}

/// 抓帧前把所有「会出现在屏幕上」的自家窗口都收起来。
/// 除了面板/覆盖层，JSON 工具窗和设置窗也会被截进去。
fn hide_own_windows(app: &AppHandle) {
    use tauri::Manager;

    let mut hidden: Vec<String> = Vec::new();
    let mut seen = 0usize;
    // 除了正在作为遮罩的覆盖层，把所有自家窗口都收起来：
    // 面板、JSON、设置、以及全部贴图窗，一个都不留
    for (label, window) in app.webview_windows() {
        seen += 1;
        if label == SHOT_LABEL {
            continue;
        }
        let visible = crate::win::really_visible(&window);
        if std::env::var_os("XTOOLS_DEBUG").is_some() {
            eprintln!("[shot] 自家窗口 {label} 可见={visible}");
        }
        if visible {
            crate::win::hide_now(&window);
            // 主面板不记入恢复列表：它是为「干净画面」临时藏起来的，
            // 截图结束不该再弹回来（会让用户看到闪一下）
            if label != crate::MAIN_LABEL {
                hidden.push(label);
            }
        }
    }
    // 兜底：枚举不到时按已知 label 逐个处理
    if seen == 0 {
        for label in [crate::MAIN_LABEL, JSON_LABEL, SETTINGS_LABEL] {
            if let Some(window) = app.get_webview_window(label) {
                if crate::win::really_visible(&window) {
                    crate::win::hide_now(&window);
                    if label != crate::MAIN_LABEL {
                        hidden.push(label.to_string());
                    }
                }
            }
        }
    }
    eprintln!("[shot] 抓帧前隐藏自家窗口 {} 个：{hidden:?}", hidden.len());
    if let Ok(mut guard) = hidden_for_capture().lock() {
        *guard = hidden;
    }
}

fn restore_own_windows(app: &AppHandle) {
    let labels: Vec<String> = match hidden_for_capture().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => Vec::new(),
    };
    for label in labels {
        if let Some(window) = app.get_webview_window(&label) {
            crate::win::show_now(&window);
        }
    }
}

/// 只恢复贴图窗，不动主面板/JSON/设置。
/// 提交完截图后主面板不该重新弹出来（用户已经离开面板流程了）。
fn restore_pins_only(app: &AppHandle) {
    use tauri::Manager;

    let labels: Vec<String> = match hidden_for_capture().lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(_) => Vec::new(),
    };
    for label in labels {
        if !label.starts_with("pin-") {
            continue;
        }
        if let Some(window) = app.get_webview_window(&label) {
            crate::win::show_now(&window);
        }
    }
}

fn frozen() -> &'static Mutex<Option<capture::Frame>> {
    FROZEN.get_or_init(|| Mutex::new(None))
}

fn pins() -> &'static Mutex<HashMap<u32, Vec<u8>>> {
    PINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_rect() -> &'static Mutex<Option<(i32, i32, u32, u32)>> {
    LAST_RECT.get_or_init(|| Mutex::new(None))
}

/// 覆盖窗最近一次覆盖的屏幕矩形（物理像素）。
pub fn last_shot_rect() -> Option<(i32, i32, u32, u32)> {
    *last_rect().lock().ok()?
}

fn overlay_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(SHOT_LABEL)
}

/// 去掉窗口类的 `CS_DROPSHADOW` 样式。
///
/// Tauri 的 `.shadow(false)` 在 Win10 上管不到分层窗口，系统仍会沿窗口类样式
/// 画一圈投影；贴图窗是无边框透明窗，那圈影看起来就像图片自带的阴影。
#[cfg(windows)]
fn kill_drop_shadow(window: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetClassLongPtrW, SetClassLongPtrW, GCL_STYLE};

    const CS_DROPSHADOW: u32 = 0x0002_0000;

    if let Ok(hwnd) = window.hwnd() {
        let handle = HWND(hwnd.0 as *mut core::ffi::c_void);
        unsafe {
            let style = GetClassLongPtrW(handle, GCL_STYLE);
            if style != 0 {
                let cleaned = (style as u32) & !CS_DROPSHADOW;
                if cleaned != style as u32 {
                    SetClassLongPtrW(handle, GCL_STYLE, cleaned as isize);
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn kill_drop_shadow(_window: &tauri::WebviewWindow) {}

/// 关掉窗口显示/隐藏的 DWM 过渡动画。
/// 覆盖层弹出时如果带淡入动画，看起来就是一次「闪白」，capio 同样做了这一步。
fn disable_transitions(window: &tauri::WebviewWindow) {
    use windows::Win32::Foundation::HWND;

    // DWMWA_TRANSITIONS_FORCEDISABLED = 14
    const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 14;

    if let Ok(hwnd) = window.hwnd() {
        let handle = HWND(hwnd.0 as *mut core::ffi::c_void);
        unsafe {
            use windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE;
            let value: i32 = 1;
            let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                handle,
                DWMWINDOWATTRIBUTE(DWMWA_TRANSITIONS_FORCEDISABLED as i32),
                &value as *const i32 as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}

fn ensure_overlay(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(window) = overlay_window(app) {
        return Ok(window);
    }
    WebviewWindowBuilder::new(app, SHOT_LABEL, WebviewUrl::App("index.html#shot".into()))
        .title("xTools Shot")
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .visible(false)
        .focused(true)
        .build()
}

/// 整个虚拟桌面（所有显示器合起来的矩形）。
/// 只取光标所在显示器会导致「另一块屏截不到」。
pub fn virtual_screen_public() -> (i32, i32, u32, u32) {
    virtual_screen()
}

#[cfg(windows)]
fn virtual_screen() -> (i32, i32, u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w > 0 && h > 0 {
            (x, y, w as u32, h as u32)
        } else {
            (0, 0, 1920, 1080)
        }
    }
}

#[cfg(not(windows))]
fn virtual_screen() -> (i32, i32, u32, u32) {
    (0, 0, 1920, 1080)
}

/// 启动时预先把覆盖层建好（隐藏）。这样首次截图不需要现建窗口，
/// 既没有 WebView2 白屏闪烁，也不会出现「刚建好还没挪到全屏」的窗口。
pub fn prewarm(app: &AppHandle) {
    if overlay_window(app).is_some() {
        return;
    }
    // 直接按主显示器全屏尺寸建好：这样即使后续 set_position/set_size 有延迟，
    // 覆盖层也已经是正确几何，不会出现「拖选位置 vs 截取位置」偏移
    let (vx, vy, vw, vh) = virtual_screen();
    let scale = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let (pw, ph) = (vw as f64 / scale, vh as f64 / scale);
    let (pvw, pvh) = (vx as f64 / scale, vy as f64 / scale);

    let app = app.clone();
    std::thread::spawn(move || {
        if let Ok(window) = WebviewWindowBuilder::new(
            &app,
            SHOT_LABEL,
            WebviewUrl::App("index.html#shot".into()),
        )
        .inner_size(pw, ph)
        .position(pvw, pvh)
        .title("xTools Shot")
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .visible(false)
        .build()
        {
            let _ = window.hide();
            eprintln!("[shot] 覆盖层已预热");
        }
    });
}

/// 原生覆盖层截图入口（热键调用）。
/// 用 Win32 + GDI 绘制，绕开 WebView2 合成器，做到「按下即出」。
pub fn start_native(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        use tauri::Manager;

        // 抓帧前把自家窗口全收起来（原生覆盖层是不透明的，露出一点都会被抓进图）
        let main_win = app.get_webview_window(crate::MAIN_LABEL);
        if let Some(ref window) = main_win {
            crate::win::hide_now(window);
        }
        hide_own_windows(&app);
        std::thread::sleep(std::time::Duration::from_millis(80));

        let selection = crate::overlay_native::pick_region(&app);

        // 立刻恢复面板（Win32 显示，否则 Tauri 缓存会让 show() 变成空操作）
        if let Some(ref window) = main_win {
            crate::win::show_now(window);
        }
        restore_own_windows(&app);

        let Some(sel) = selection else {
            return;
        };
        if sel.w < 2 || sel.h < 2 {
            return;
        }

        match commit(&app, sel.x, sel.y, sel.w, sel.h, sel.pin, &[]) {
            Ok(_) => eprintln!("[shot] 原生截图完成 pin={}", sel.pin),
            Err(err) => eprintln!("[shot] 原生截图提交失败：{err}"),
        }
    });
}

/// 前端通知「背景图已经解码并画好」，可以显示覆盖层了。
pub fn mark_ready() {
    READY.store(true, Ordering::SeqCst);
}

/// 热键入口：打开/关闭覆盖窗。
pub fn toggle(app: &AppHandle) {
    if let Some(window) = overlay_window(app) {
        // 必须用 Win32 真查：我们用 ShowWindow 直接隐藏，Tauri 内部状态还停在「可见」，
        // 用它判断会导致每次按热键都走「隐藏」分支，永远打不开
        if crate::win::really_visible(&window) {
            disable_transitions(&window);
            crate::win::hide_now(&window);
            return;
        }
    }
    begin(app);
}

/// 显示覆盖窗并返回该屏的物理矩形。
///
/// 首次创建放到后台线程：热键回调可能在主线程上，直接建窗会自锁。
pub fn begin(app: &AppHandle) -> Option<serde_json::Value> {
    // 覆盖整个虚拟桌面（所有显示器），否则另一块屏截不到
    let (ox, oy, sw, sh) = virtual_screen();

    if let Ok(mut guard) = last_rect().lock() {
        *guard = Some((ox, oy, sw, sh));
    }

    // 抓帧前先收起自家界面：面板/上一轮覆盖层如果还可见，会被截进图里。
    // 隐藏后轮询确认，别只固定 sleep（机器慢时窗口还没真消失）
    let mut any_hidden = false;
    for label in ["shot", crate::MAIN_LABEL] {
        if let Some(window) = app.get_webview_window(label) {
            if crate::win::really_visible(&window) {
                crate::win::hide_now(&window);
                any_hidden = true;
            }
        }
    }
    if any_hidden {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            // 必须用 Win32 真查：Tauri 的 is_visible() 在 hide() 投递后立刻返回 false
            let still_visible = ["shot", crate::MAIN_LABEL]
                .iter()
                .filter_map(|label| app.get_webview_window(label))
                .any(|window| crate::win::really_visible(&window));
            if !still_visible {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        // 再等一帧，让 DWM 真正把窗口从合成里移除
        crate::win::flush_composition();
        std::thread::sleep(std::time::Duration::from_millis(60));
        eprintln!("[shot] 抓帧前已收起自家窗口");
    }

    hide_own_windows(app);

    // 激进手段：把面板临时移到屏幕外(-9999, -9999)
    // 因为 Win32 ShowWindow 在某些机器上有延迟，仅凭隐藏无法保证窗口不被截进去
    // 直接挪窗口位置是最可靠的物理隐藏方法
    let main_win = app.get_webview_window(crate::MAIN_LABEL);
    if let Some(ref window) = main_win {
        let _ = window.set_position(Position::Physical(PhysicalPosition::new(-9999, -9999)));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // 关键：在覆盖层出现之前抓冻结帧，避免把半透明遮罩一起截进图里
    let capture_result = capture::capture_rect(ox, oy, sw as i32, sh as i32);

    // 冻结帧的 PNG（base64），前端拿它当覆盖层背景图。
    // 这样用户看到的是「拍下来的画面」，而不是实时桌面：
    // 任务栏被窗口盖住、桌面有动画都不会影响选区视觉。
    let mut background: Option<String> = None;
    match capture_result {
        Ok(frame) => {
            if std::env::var_os("XTOOLS_SHOT_DUMP").is_some() {
                if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
                    let path = std::path::PathBuf::from(dir)
                        .join("xtools")
                        .join("shots")
                        .join("frozen.png");
                    let _ = frame.save_png(&path);
                    eprintln!("[shot] 冻结帧已保存：{}", path.display());
                }
            }
            if let Ok(png) = frame.to_png_bytes() {
                use base64::Engine as _;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
                background = Some(format!("data:image/png;base64,{encoded}"));
            }
            *frozen().lock().unwrap() = Some(frame)
        }
        Err(err) => eprintln!("[shot] 冻结帧抓取失败：{err}"),
    }

    let payload = serde_json::json!({
        "x": ox,
        "y": oy,
        "width": sw,
        "height": sh,
        "background": background,
    });

    if let Some(window) = overlay_window(app) {
        let _ = window.set_position(Position::Physical(PhysicalPosition::new(ox, oy)));
        let _ = window.set_size(Size::Physical(PhysicalSize::new(sw, sh)));
        disable_transitions(&window);

        // 先让前端把背景图解码好，再显示窗口。
        // 直接 show() 的话 WebView2 还没画出内容，用户先看到一帧空白 —— 那就是「闪屏」。
        // capio 的做法同理：窗口显示前先把位图 composite 好，第一帧就是真实内容。
        READY.store(false, Ordering::SeqCst);
        let _ = window.emit("shot:prepare", payload.clone());

        let app_bg = app.clone();
        let payload_bg = payload.clone();
        let main_bg = main_win.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(700);
            while std::time::Instant::now() < deadline && !READY.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if let Some(window) = app_bg.get_webview_window(SHOT_LABEL) {
                // 用 Win32 显示：hide_now 之后 Tauri 的可见性缓存还是 true，
                // 直接调 show() 会被当成空操作
                crate::win::show_now(&window);
                // 显示后校验：偶发显示不成功（窗口/合成竞态），重试几次
                let mut tries = 0;
                while !crate::win::really_visible(&window) && tries < 8 {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    crate::win::show_now(&window);
                    tries += 1;
                }
                let _ = window.set_focus();
                crate::win::force_foreground(&window);
                let _ = window.emit("shot:begin", payload_bg);
            }
            // 覆盖层已经显示出来，这时才把面板从屏幕外挪回来，用户看不到跳变
            if let Some(ref window) = main_bg {
                let _ = window.set_position(Position::Physical(PhysicalPosition::new(0, 0)));
            }
        });
        return Some(payload);
    }

    let app = app.clone();
    let emit_payload = payload.clone();
    let scale = app
        .primary_monitor()
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let logical_w = (sw as f64 / scale).max(1.0);
    let logical_h = (sh as f64 / scale).max(1.0);
    let logical_x = ox as f64 / scale;
    let logical_y = oy as f64 / scale;
    std::thread::spawn(move || {
        match WebviewWindowBuilder::new(&app, SHOT_LABEL, WebviewUrl::App("index.html#shot".into()))
            .title("xTools Shot")
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .shadow(false)
            .visible(false)
            .focused(true)
            // 关键：建窗时就给全屏尺寸和位置。之前先建默认大小(800x600@52,52)
            // 再挪过去，中间有几秒窗口停在错误位置，用户此时拖选 → 截图整体偏移
            .inner_size(logical_w, logical_h)
            .position(logical_x, logical_y)
            .build()
        {
            Ok(window) => {
                let _ = window
                    .set_position(Position::Physical(PhysicalPosition::new(ox, oy)));
                let _ = window.set_size(Size::Physical(PhysicalSize::new(sw, sh)));
                let _ = window.show();
                let _ = window.set_focus();
                let _ = window.emit("shot:begin", emit_payload);
            }
            Err(err) => eprintln!("[shot] 创建覆盖窗失败：{err}"),
        }
    });

    Some(payload)
}

/// 诊断用：抓一块屏幕直接贴图，不写剪贴板。
pub fn pin_preview(app: &AppHandle, x: i32, y: i32, width: i32, height: i32) -> Result<u32, String> {
    let frame = capture::capture_rect(x, y, width, height)?;
    create_pin(app, &frame, x, y)
}

/// 提交选区：隐藏覆盖窗 → 抓屏 → 剪贴板（+ 可选贴图）。
///
/// 剪贴板写失败（例如锁屏期间系统拒绝访问）不算整体失败：仍然落盘与贴图，
/// 把告警带回前端提示用户。
pub fn commit(
    app: &AppHandle,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    pin: bool,
    ops: &[crate::annotate::Op],
) -> Result<serde_json::Value, String> {
    if width < 2 || height < 2 {
        cancel(app);
        return Err("选区太小".into());
    }
    if let Some(window) = overlay_window(app) {
        // 用 Win32 隐藏：窗口是用 show_now() 显示的，Tauri 内部状态仍是「隐藏」，
        // 直接调 hide() 会被当成空操作，覆盖层就一直留在屏幕上
        disable_transitions(&window);
        crate::win::hide_now(&window);
    }
    // 覆盖层已隐藏；优先用冻结帧裁剪，拿不到再现场抓（保底）
    let mut frame = {
        let mut guard = frozen().lock().unwrap();
        match guard.take() {
            Some(frozen_frame) => frozen_frame
                .crop(x - frozen_frame.x, y - frozen_frame.y, width as u32, height as u32)
                .ok_or_else(|| "冻结帧裁剪失败".to_string())?,
            None => {
                std::thread::sleep(std::time::Duration::from_millis(80));
                capture::capture_rect(x, y, width, height)?
            }
        }
    };
    // 这里不恢复主面板：它是在 begin() 抓帧时为「干净画面」而隐藏的，
    // 用户按 F1 后就离开了面板流程，提交完再弹出来会「闪一下」。
    // 贴图窗则要恢复——它们本来就该留在屏幕上。
    restore_pins_only(app);
    if !ops.is_empty() {
        crate::annotate::apply(&mut frame, ops);
    }
    let frame = frame;

    let mut warnings: Vec<String> = Vec::new();
    let clipboard_ok = match frame.to_clipboard() {
        Ok(()) => true,
        Err(err) => {
            warnings.push(format!("剪贴板写入失败：{err}"));
            false
        }
    };

    let mut saved: Option<String> = None;
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        let path = std::path::PathBuf::from(dir)
            .join("xtools")
            .join("shots")
            .join(format!("shot-{}.png", now_millis()));
        match frame.save_png(&path) {
            Ok(()) => saved = Some(path.to_string_lossy().into_owned()),
            Err(err) => warnings.push(format!("保存失败：{err}")),
        }
    }

    let mut pin_id: Option<u32> = None;
    if pin {
        match create_pin(app, &frame, x, y) {
            Ok(id) => pin_id = Some(id),
            Err(err) => warnings.push(format!("贴图失败：{err}")),
        }
    }

    Ok(serde_json::json!({
        "clipboard": clipboard_ok,
        "saved": saved,
        "pin": pin_id,
        "warnings": warnings,
    }))
}

pub fn cancel(app: &AppHandle) {
    if let Some(window) = overlay_window(app) {
        // 关掉过渡动画再隐藏，否则 Esc 会看到窗口「缩一下」的 DWM 动画
        disable_transitions(&window);
        crate::win::hide_now(&window);
    }
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn create_pin(app: &AppHandle, frame: &capture::Frame, x: i32, y: i32) -> Result<u32, String> {
    let id = PIN_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut png = Vec::new();
    {
        let rgba = frame.to_rgba();
        let image = image::RgbaImage::from_raw(frame.width, frame.height, rgba)
            .ok_or_else(|| "贴图尺寸不匹配".to_string())?;
        image
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
    }
    pins().lock().unwrap().insert(id, png);

    let label = format!("pin-{id}");
    let scale = app
        .monitor_from_point(x as f64, y as f64)
        .ok()
        .flatten()
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);

    let logical_w = (frame.width as f64 / scale).max(24.0);
    let logical_h = (frame.height as f64 / scale).max(24.0);
    let pos_x = x as f64 / scale;
    let pos_y = y as f64 / scale;
    let pixel_w = frame.width;
    let pixel_h = frame.height;

    // 贴图窗同样在后台线程创建，避免命令线程把主线程等死
    let app = app.clone();
    std::thread::spawn(move || {
        // 贴图窗留 1px 边框空间：透明窗口 + 内侧画边框
        let border: i32 = 1;
        let outer_w = pixel_w + (border * 2) as u32;
        let outer_h = pixel_h + (border * 2) as u32;
        let outer_x = x - border;
        let outer_y = y - border;
        let logical_w = outer_w as f64 / scale;
        let logical_h = outer_h as f64 / scale;
        let pos_x = outer_x as f64 / scale;
        let pos_y = outer_y as f64 / scale;

        match WebviewWindowBuilder::new(
            &app,
            &label,
            WebviewUrl::App(format!("index.html#pin/{id}").into()),
        )
        .title("xTools Pin")
        .inner_size(logical_w, logical_h)
        .position(pos_x, pos_y)
        .decorations(false)
        // 透明窗口才能在图片外围画边框
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .build()
        {
            Ok(window) => {
                kill_drop_shadow(&window);
                if let Ok(mut guard) = pin_base().lock() {
                    guard.insert(id, (pixel_w, pixel_h));
                }
                // 按物理像素精确对齐，避免 logical→physical 取整后图片被拉伸出一条缝
                let _ = window.set_size(Size::Physical(PhysicalSize::new(outer_w, outer_h)));
                let _ = window.set_position(Position::Physical(PhysicalPosition::new(outer_x, outer_y)));
                // 显式显示：transparent 窗口有时不会自动出现在屏幕上，
                // 用 Win32 直调保证它真的显示出来（Tauri 的 show() 也可能被缓存吃掉）
                crate::win::show_now(&window);
                let _ = window.set_focus();
                crate::win::force_foreground(&window);
                eprintln!("[pin] 贴图窗已创建 id={id} {outer_w}x{outer_h}");
            }
            Err(err) => eprintln!("[pin] 创建贴图窗失败：{err}"),
        }
    });

    Ok(id)
}

/// 贴图窗用自己的那一段 PNG（ArrayBuffer 回传）。
pub fn pin_bytes(id: u32) -> Option<Vec<u8>> {
    pins().lock().ok()?.get(&id).cloned()
}

/// 缩放贴图窗：按比例改窗口尺寸，内容跟着缩放。
pub fn zoom_pin(app: &AppHandle, id: u32, factor: f64) -> Result<(), String> {
    let window = app
        .get_webview_window(&format!("pin-{id}"))
        .ok_or_else(|| "贴图窗口不存在".to_string())?;

    let size = window.inner_size().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    eprintln!("[pin] zoom 进入 id={id} factor={factor} 当前={}x{}", size.width, size.height);

    // 用「物理像素」算，并记录每个贴图的原始尺寸作为基准。
    // 原来用 inner_size() 连乘，反复缩放会累积 logical↔physical 的取整误差，
    // 越缩越偏、还容易变成 47x47 这种怪尺寸。
    let base = pin_base_size(id).unwrap_or((size.width, size.height));
    let factor = factor.clamp(0.25, 4.0);

    let current_ratio = size.width as f64 / base.0.max(1) as f64;
    let next_ratio = (current_ratio * factor).clamp(0.2, 6.0);

    let width = ((base.0 as f64 * next_ratio).round() as u32).max(24);
    let height = ((base.1 as f64 * next_ratio).round() as u32).max(24);

    let _ = scale;
    eprintln!("[pin] zoom 设置 {width}x{height}");
    // 以窗口中心为锚点缩放：只改尺寸会让窗口「往右下长」，
    // 看起来像图片被裁掉一块。按中心保持不动才是等比缩放的手感。
    let pos = window.outer_position().ok();
    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(width, height)));
    if let (Some(origin), Ok(new_size)) = (pos, window.outer_size()) {
        let dx = (size.width as i64 - new_size.width as i64) / 2;
        let dy = (size.height as i64 - new_size.height as i64) / 2;
        let nx = origin.x + dx as i32;
        let ny = origin.y + dy as i32;
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(nx, ny)));
    }
    Ok(())
}

/// 把贴图重新塞回剪贴板（右键菜单「复制」）。
pub fn copy_pin(id: u32) -> Result<(), String> {
    let png = pin_bytes(id).ok_or_else(|| "贴图数据不存在".to_string())?;
    let image = image::load_from_memory(&png).map_err(|e| e.to_string())?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();

    let mut bgra = rgba.into_raw();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    let frame = capture::Frame {
        x: 0,
        y: 0,
        width,
        height,
        bgra,
    };
    frame.to_clipboard()
}

pub fn close_pin(app: &AppHandle, id: u32) {
    if let Some(window) = app.get_webview_window(&format!("pin-{id}")) {
        let _ = window.close();
    }
    pins().lock().ok().map(|mut map| map.remove(&id));
}

// ---------------------------------------------------------------- JSON 窗口

pub const JSON_LABEL: &str = "json";

static PENDING_JSON: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn pending_json() -> &'static Mutex<Option<String>> {
    PENDING_JSON.get_or_init(|| Mutex::new(None))
}

/// 打开（或聚焦）JSON 工具窗口，可附带一段初始内容。
///
/// 注意：窗口创建必须放到后台线程。同步命令在主线程执行，
/// 而 `WebviewWindowBuilder::build()` 需要回主线程——直接调用会自己等自己卡死。
pub fn open_json(app: &AppHandle, text: Option<String>) -> Result<(), String> {
    if let Some(text) = text.clone() {
        *pending_json().lock().unwrap() = Some(text);
    }

    if let Some(window) = app.get_webview_window(JSON_LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        if let Some(text) = text {
            let _ = window.emit("json:set", text);
        }
        return Ok(());
    }

    let app = app.clone();
    std::thread::spawn(move || {
        match WebviewWindowBuilder::new(&app, JSON_LABEL, WebviewUrl::App("index.html#json".into()))
            .title("xTools · JSON")
            .inner_size(960.0, 640.0)
            .min_inner_size(480.0, 320.0)
            .center()
            .build()
        {
            Ok(window) => {
                // 新窗口偶尔抢不到前台，补几次（点击过面板时通常一次就够）
                for delay in [0u64, 120, 320] {
                    if delay > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(delay));
                    }
                    let _ = window.set_focus();
                    let _ = window.unminimize();
                    crate::win::force_foreground(&window);
                }
            }
            Err(err) => eprintln!("[json] 创建窗口失败：{err}"),
        }
    });

    Ok(())
}

/// 前端挂载后取走待处理内容（首次开窗时事件可能早于监听）。
pub fn take_pending_json() -> Option<String> {
    pending_json().lock().ok()?.take()
}

pub fn close_json(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(JSON_LABEL) {
        let _ = window.hide();
    }
}

// ---------------------------------------------------------------- 设置窗口

pub const SETTINGS_LABEL: &str = "settings";

pub fn open_settings(app: &AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(SETTINGS_LABEL) {
        // 已存在：用 Win32 显示并抢前台。
        // 只调 show() 的话，窗口可能藏在主面板后面，看起来像「没打开」。
        crate::win::show_now(&window);
        let _ = window.set_focus();
        crate::win::force_foreground(&window);
        // 校验：显示后如果仍不可见，说明被其它窗口压住了，再抢一次
        if !crate::win::really_visible(&window) {
            let _ = window.set_focus();
            crate::win::force_foreground(&window);
        }
        if crate::debug_on() {
            eprintln!("[settings] 已显示已有窗口 visible={}", crate::win::really_visible(&window));
        }
        return Ok(());
    }

    // 同 JSON 窗口：必须在后台线程创建，避免主线程自锁
    let app = app.clone();
    std::thread::spawn(move || {
        match WebviewWindowBuilder::new(
            &app,
            SETTINGS_LABEL,
            WebviewUrl::App("index.html#settings".into()),
        )
        .title("xTools · 设置")
        .inner_size(560.0, 640.0)
        .min_inner_size(480.0, 480.0)
        .center()
        .build()
        {
            Ok(window) => {
                // 新建后也要 Win32 显示 + 抢前台，否则可能被主面板压住
                crate::win::show_now(&window);
                let _ = window.set_focus();
                crate::win::force_foreground(&window);
                if crate::debug_on() {
                    eprintln!("[settings] 窗口已创建 visible={}", crate::win::really_visible(&window));
                }
            }
            Err(err) => eprintln!("[settings] 创建窗口失败：{err}"),
        }
    });

    Ok(())
}

pub fn close_settings(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(SETTINGS_LABEL) {
        let _ = window.close();
    }
}
