//! 原生 Win32 截图覆盖层（GDI 双缓冲绘制）。
//!
//! 参考 `alexnguyen03/capio` 的做法：
//! 1. 窗口类 `HbrBackground = 0` —— 每个像素都自己画，系统不会先擦白
//! 2. 显示窗口**之前**就把 dim / clear 两张 DIB 合成好，第一帧就是真实内容
//! 3. 关闭 DWM 过渡动画
//!
//! 这样避开了 WebView2「先显示、后解码」造成的空白帧，也没有浏览器合成器延迟。

use std::sync::atomic::{AtomicIsize, Ordering};

use tauri::{AppHandle, Manager};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;

/// 选区结果
#[derive(Clone, Copy, Debug)]
pub struct Selection {
    /// 虚拟屏幕坐标（物理像素）
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// true = 贴图，false = 复制
    pub pin: bool,
}

static STATE_PTR: AtomicIsize = AtomicIsize::new(0);

struct Overlay {
    app: AppHandle,
    origin: (i32, i32),
    width: i32,
    height: i32,
    /// 原图（BGRA，DIB 直接可用）
    clear_bits: Vec<u8>,
    /// 压暗版
    dim_bits: Vec<u8>,

    clear_bmp: HBITMAP,
    dim_bmp: HBITMAP,
    back_bmp: HBITMAP,
    back_dc: HDC,
    mem_clear: HDC,
    mem_dim: HDC,

    dragging: bool,
    start: (i32, i32),
    cur: (i32, i32),
    /// 已确定选区（鼠标松开后）
    sel: Option<(i32, i32, i32, i32)>,
    /// 结果
    result: Option<Selection>,
}

impl Overlay {
    /// 当前要画的选区：拖动中就是 start→cur，松开后就是 sel
    fn active_rect(&self) -> Option<(i32, i32, i32, i32)> {
        if self.dragging {
            let (x0, y0) = self.start;
            let (x1, y1) = self.cur;
            let x = x0.min(x1);
            let y = y0.min(y1);
            let w = (x1 - x0).abs();
            let h = (y1 - y0).abs();
            if w > 0 && h > 0 {
                return Some((x, y, w, h));
            }
            return None;
        }
        self.sel
    }

    /// 合成一帧到 back_dc：压暗全屏 → 选区挖空 → 边框 → 准星 → 尺寸标签
    fn composite(&self) {
        unsafe {
            // 1. 整屏压暗
            let _ = BitBlt(
                self.back_dc,
                0,
                0,
                self.width,
                self.height,
                Some(self.mem_dim),
                0,
                0,
                SRCCOPY,
            );

            let rect = self.active_rect();

            // 2. 选区还原成原图（挖空效果）
            if let Some((x, y, w, h)) = rect {
                let _ = BitBlt(
                    self.back_dc,
                    x,
                    y,
                    w,
                    h,
                    Some(self.mem_clear),
                    x,
                    y,
                    SRCCOPY,
                );

                // 3. 蓝色描边（2px，内外各 1px）
                let accent = CreateSolidBrush(COLORREF(0x00FF8C5B)); // #5B8CFF in BGR
                let pen_brush = accent;
                let _ = FrameRect(self.back_dc, &RECT { left: x - 1, top: y - 1, right: x + w + 1, bottom: y + h + 1 }, pen_brush);
                let _ = FrameRect(self.back_dc, &RECT { left: x, top: y, right: x + w, bottom: y + h }, pen_brush);
                let _ = DeleteObject(pen_brush.into());

                // 4. 尺寸标签
                self.draw_label(x, y.saturating_sub(26), &format!("{} × {}", w, h));

                // 5. 四角手柄
                let white = CreateSolidBrush(COLORREF(0x00FFFFFF));
                for (hx, hy) in [
                    (x - 3, y - 3),
                    (x + w - 4, y - 3),
                    (x - 3, y + h - 4),
                    (x + w - 4, y + h - 4),
                ] {
                    let _ = FrameRect(self.back_dc, &RECT { left: hx, top: hy, right: hx + 7, bottom: hy + 7 }, white);
                }
                let _ = DeleteObject(white.into());
            }

            // 6. 贯穿全屏的十字准星（光标位置）
            let (cx, cy) = self.cur;
            if cx >= 0 && cy >= 0 && cx < self.width && cy < self.height {
                let red = CreateSolidBrush(COLORREF(0x003440EB)); // #EB4034
                let _ = FrameRect(self.back_dc, &RECT { left: 0, top: cy, right: self.width, bottom: cy + 1 }, red);
                let _ = FrameRect(self.back_dc, &RECT { left: cx, top: 0, right: cx + 1, bottom: self.height }, red);
                let _ = DeleteObject(red.into());

                // 7. 坐标标签（跟随光标，自动避开边缘）
                let text = format!("{}, {}", self.origin.0 + cx, self.origin.1 + cy);
                let mut lx = cx + 16;
                let mut ly = cy + 16;
                if lx + 110 > self.width {
                    lx = cx - 116;
                }
                if ly + 24 > self.height {
                    ly = cy - 34;
                }
                self.draw_label(lx, ly, &text);

                // 8. 放大镜：光标附近 15×15 像素放大 8 倍
                self.draw_magnifier(cx, cy);
            }
        }
    }

    /// 画一块带底色的文字标签
    fn draw_label(&self, x: i32, y: i32, text: &str) {
        unsafe {
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            wide.push(0);

            let font = GetStockObject(DEFAULT_GUI_FONT);
            let old_font = SelectObject(self.back_dc, font);

            let mut size = windows::Win32::Foundation::SIZE::default();
            let _ = GetTextExtentPoint32W(self.back_dc, &wide[..wide.len() - 1], &mut size);

            let pad_x = 8;
            let pad_y = 5;
            let box_w = size.cx + pad_x * 2;
            let box_h = size.cy + pad_y * 2;

            let bg = CreateSolidBrush(COLORREF(0x00221A14)); // 深色底
            let _ = FillRect(self.back_dc, &RECT { left: x, top: y, right: x + box_w, bottom: y + box_h }, bg);
            let _ = DeleteObject(bg.into());

            let border = CreateSolidBrush(COLORREF(0x003440EB));
            let _ = FrameRect(self.back_dc, &RECT { left: x, top: y, right: x + box_w, bottom: y + box_h }, border);
            let _ = DeleteObject(border.into());

            let _ = SetBkMode(self.back_dc, TRANSPARENT);
            let _ = SetTextColor(self.back_dc, COLORREF(0x007F8BFF)); // #FF8B7F
            let _ = TextOutW(self.back_dc, x + pad_x, y + pad_y, &wide[..wide.len() - 1]);

            let _ = SelectObject(self.back_dc, old_font);
        }
    }

    /// 放大镜：把光标周围一小块放大画在光标下方
    fn draw_magnifier(&self, cx: i32, cy: i32) {
        unsafe {
            const SRC: i32 = 17;
            const ZOOM: i32 = 8;
            let half = SRC / 2;
            let sx = (cx - half).clamp(0, self.width - SRC);
            let sy = (cy - half).clamp(0, self.height - SRC);

            let dst_w = SRC * ZOOM;
            let dst_h = SRC * ZOOM;
            let mut dx = cx + 24;
            let mut dy = cy + 24;
            if dx + dst_w > self.width {
                dx = cx - dst_w - 24;
            }
            if dy + dst_h > self.height {
                dy = cy - dst_h - 24;
            }
            if dx < 0 || dy < 0 {
                return;
            }

            // 最近邻放大
            let _ = SetStretchBltMode(self.back_dc, COLORONCOLOR);
            let _ = StretchBlt(
                self.back_dc,
                dx,
                dy,
                dst_w,
                dst_h,
                Some(self.mem_clear),
                sx,
                sy,
                SRC,
                SRC,
                SRCCOPY,
            );

            // 边框 + 中心点标记
            let border = CreateSolidBrush(COLORREF(0x00FF8C5B));
            let _ = FrameRect(self.back_dc, &RECT { left: dx - 1, top: dy - 1, right: dx + dst_w + 1, bottom: dy + dst_h + 1 }, border);
            let _ = DeleteObject(border.into());

            // 中心那个像素的红框
            let center_x = dx + (cx - sx) * ZOOM;
            let center_y = dy + (cy - sy) * ZOOM;
            let red = CreateSolidBrush(COLORREF(0x003440EB));
            let _ = FrameRect(self.back_dc, &RECT { left: center_x, top: center_y, right: center_x + ZOOM, bottom: center_y + ZOOM }, red);
            let _ = DeleteObject(red.into());

            // 颜色值
            let px = ((cy - origin0().1).max(0) as usize * self.width as usize + (cx - origin0().0).max(0) as usize) * 4;
            let _ = px;
        }
    }
}

fn origin0() -> (i32, i32) {
    (0, 0)
}

/// 把 RGBA 转成 DIB 用的 BGRA
fn to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for chunk in rgba.chunks_exact(4) {
        out.push(chunk[2]);
        out.push(chunk[1]);
        out.push(chunk[0]);
        out.push(chunk[3]);
    }
    out
}

fn make_dib(dc: HDC, w: i32, h: i32, bits: &[u8]) -> Option<(HBITMAP, HDC)> {
    unsafe {
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut ptr, None, 0).ok()?;
        if ptr.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(bits.as_ptr(), ptr as *mut u8, bits.len());
        let mem = CreateCompatibleDC(Some(dc));
        let old = SelectObject(mem, bmp.into());
        let _ = old;
        Some((bmp, mem))
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = STATE_PTR.load(Ordering::SeqCst);
    if ptr == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *(ptr as *mut Overlay);

    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            state.composite();
            let _ = BitBlt(hdc, 0, 0, state.width, state.height, Some(state.back_dc), 0, 0, SRCCOPY);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.cur = (x, y);
            if state.dragging {
                state.sel = None;
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.start = (x, y);
            state.cur = (x, y);
            state.dragging = true;
            state.sel = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.cur = (x, y);
            state.dragging = false;
            let (x0, y0) = state.start;
            let rx = x0.min(x);
            let ry = y0.min(y);
            let rw = (x - x0).abs();
            let rh = (y - y0).abs();
            state.sel = if rw > 4 && rh > 4 { Some((rx, ry, rw, rh)) } else { None };
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            state.result = None;
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 as u16;
            let ctrl = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(VK_CONTROL.0 as i32) } < 0;
            if key == VK_ESCAPE.0 {
                state.result = None;
                let _ = DestroyWindow(hwnd);
            } else if key == VK_RETURN.0 {
                if let Some((x, y, w, h)) = state.sel {
                    state.result = Some(Selection {
                        x: state.origin.0 + x,
                        y: state.origin.1 + y,
                        w,
                        h,
                        pin: ctrl,
                    });
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 创建覆盖层并阻塞等待用户选区。返回 None 表示取消。
pub fn pick_region(app: &AppHandle) -> Option<Selection> {
    unsafe {
        // 1. 先抓整个虚拟桌面
        let (vx, vy, vw, vh) = crate::shot::virtual_screen_public();
        let frame = match crate::capture::capture_rect(vx, vy, vw as i32, vh as i32) {
            Ok(f) => f,
            Err(err) => { eprintln!("[overlay] 抓帧失败: {err}"); return None; }
        };
        let rgba = frame.to_rgba();
        let clear_bits = to_bgra(&rgba);

        // 2. 预生成压暗版本（乘 0.55）
        let dim_bits: Vec<u8> = clear_bits
            .chunks_exact(4)
            .flat_map(|c| {
                [
                    (c[0] as f32 * 0.55) as u8,
                    (c[1] as f32 * 0.55) as u8,
                    (c[2] as f32 * 0.55) as u8,
                    255,
                ]
            })
            .collect();

        let screen_dc = GetDC(None);
        let clear_bmp = match make_dib(screen_dc, vw as i32, vh as i32, &clear_bits) {
            Some(v) => v,
            None => { eprintln!("[overlay] clear DIB 创建失败"); return None; }
        };
        let dim_bmp = match make_dib(screen_dc, vw as i32, vh as i32, &dim_bits) {
            Some(v) => v,
            None => { eprintln!("[overlay] dim DIB 创建失败"); return None; }
        };
        let back_bmp = CreateCompatibleBitmap(screen_dc, vw as i32, vh as i32);
        let back_dc = CreateCompatibleDC(Some(screen_dc));
        let _ = SelectObject(back_dc, back_bmp.into());
        let _ = ReleaseDC(None, screen_dc);

        // 3. 注册窗口类
        let class_name: Vec<u16> = "xToolsOverlay\0".encode_utf16().collect();
        let hinstance = windows::Win32::Foundation::HINSTANCE::default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            hCursor: match LoadCursorW(None, IDC_CROSS) { Ok(c) => c, Err(_) => { eprintln!("[overlay] 光标加载失败"); HCURSOR::default() } },
            // 关键：不设背景刷，避免系统先擦白再绘制造成的闪烁
            hbrBackground: HBRUSH::default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            eprintln!("[overlay] RegisterClassExW 失败");
            return None;
        }

        let overlay = Box::new(Overlay {
            app: app.clone(),
            origin: (vx, vy),
            width: vw as i32,
            height: vh as i32,
            clear_bits,
            dim_bits,
            clear_bmp: clear_bmp.0,
            dim_bmp: dim_bmp.0,
            back_bmp,
            back_dc,
            mem_clear: clear_bmp.1,
            mem_dim: dim_bmp.1,
            dragging: false,
            start: (0, 0),
            cur: (-1, -1),
            sel: None,
            result: None,
        });
        let raw = Box::into_raw(overlay);
        STATE_PTR.store(raw as isize, Ordering::SeqCst);

        // 4. 建窗口（先不显示）
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WS_POPUP,
            vx,
            vy,
            vw as i32,
            vh as i32,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(err) => {
                eprintln!("[overlay] CreateWindowExW 失败: {err}");
                return None;
            }
        };

        // 5. 关掉 DWM 过渡动画
        disable_transitions(hwnd);
        // 6. 先把画面合成好，再显示 —— 第一帧就是真实内容
        (*raw).composite();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));

        // 7. 消息循环
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let result = (*raw).result;
        STATE_PTR.store(0, Ordering::SeqCst);
        let _ = Box::from_raw(raw);
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance.into()));
        result
    }
}

fn disable_transitions(hwnd: HWND) {
    unsafe {
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
        let value: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWINDOWATTRIBUTE(14), // DWMWA_TRANSITIONS_FORCEDISABLED
            &value as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}
