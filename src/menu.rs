use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, InvalidateRect, RoundRect, SelectObject,
    SetBkMode, SetTextColor, UpdateWindow, CLEARTYPE_QUALITY, DEFAULT_CHARSET, DT_CENTER, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::Sleep;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_1, VK_2, VK_3, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN,
    VK_RIGHT, VK_SPACE, VK_T, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetSystemMetrics, PeekMessageW,
    PostQuitMessage, RegisterClassExW, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
    TranslateMessage, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE, SM_CXSCREEN,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_PAINT,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};

use crate::config::{get_flag, is_zh, log_line, toggle_flag};
use crate::memory::monotonic_us;

const MENU_W: i32 = 640;
const MENU_H: i32 = 296;
const MENU_X: i32 = 64;
const MENU_Y: i32 = 96;
const TOAST_W: i32 = 560;
const TOAST_H: i32 = 88;
const TOAST_SHOW_US: u64 = 8_000_000;
const TOAST_DELAY_US: u64 = 17_000_000;

static HWND_ATOMIC: AtomicIsize = AtomicIsize::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static SELECTED: AtomicIsize = AtomicIsize::new(0);
static CLASS_NAME: OnceLock<Vec<u16>> = OnceLock::new();

static TOAST_HWND: AtomicIsize = AtomicIsize::new(0);
static TOAST_CLASS: OnceLock<Vec<u16>> = OnceLock::new();
static TOAST_ARM_AT_US: AtomicU64 = AtomicU64::new(0);
static TOAST_SHOWN_ONCE: AtomicBool = AtomicBool::new(false);
static TOAST_HIDE_AT_US: AtomicU64 = AtomicU64::new(0);

/// Called when the loading splash first starts ticking; arms a timer so the
/// hint pops up once the world has finished loading (~17 s later).
pub fn request_startup_toast() {
    if TOAST_SHOWN_ONCE.load(Ordering::Relaxed) {
        return;
    }
    let now = monotonic_us();
    let _ = TOAST_ARM_AT_US.compare_exchange(
        0,
        now.saturating_add(TOAST_DELAY_US),
        Ordering::AcqRel,
        Ordering::Relaxed,
    );
}

const MODULE_TITLES_ZH: [&str; 3] = [
    "超级精准",
    "消除屏幕抖动",
    "消除准星抖动",
];
const MODULE_DESCS_ZH: [&str; 3] = [
    "连射不抬枪 · 准星不扩圈 · 子弹不散布",
    "镜头不晃、画面不抖、FOV 稳定",
    "HUD 准星不左右上下跳动",
];
const MODULE_TITLES_EN: [&str; 3] = [
    "Super Accuracy",
    "No Screen Shake",
    "No Reticle Shake",
];
const MODULE_DESCS_EN: [&str; 3] = [
    "No recoil climb · No reticle bloom · No bullet spread",
    "No camera sway · No screen shake · Stable FOV",
    "No HUD reticle sway or bouncing",
];

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_font(px: i32, weight: u32) -> *mut c_void {
    let face = if is_zh() {
        wide("Microsoft YaHei UI")
    } else {
        wide("Segoe UI")
    };
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

fn fill_round_rect(hdc: *mut c_void, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if !brush.is_null() {
            let old = SelectObject(hdc, brush);
            let _ = RoundRect(hdc, x, y, x + w, y + h, r, r);
            SelectObject(hdc, old);
            let _ = DeleteObject(brush);
        }
    }
}

fn draw_text(
    hdc: *mut c_void,
    font: *mut c_void,
    color: u32,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    flags: u32,
) {
    unsafe {
        let old_font = SelectObject(hdc, font);
        SetTextColor(hdc, color);
        SetBkMode(hdc, TRANSPARENT as i32);
        let mut rc = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        let wtext = wide(text);
        let _ = DrawTextW(hdc, wtext.as_ptr(), -1, &mut rc, flags);
        SelectObject(hdc, old_font);
    }
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }
        let memdc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, MENU_W, MENU_H);
        let old_bmp = SelectObject(memdc, bmp);

        // Background
        let bg = CreateSolidBrush(rgb(17, 18, 24));
        let full = RECT {
            left: 0,
            top: 0,
            right: MENU_W,
            bottom: MENU_H,
        };
        FillRect(memdc, &full, bg);
        let _ = DeleteObject(bg);

        fill_round_rect(memdc, 0, 0, MENU_W, MENU_H, 18, rgb(55, 58, 74));
        fill_round_rect(memdc, 1, 1, MENU_W - 2, MENU_H - 2, 17, rgb(18, 19, 25));

        let f_title = create_font(24, FW_BOLD);
        let f_sub = create_font(12, FW_NORMAL);
        let f_row = create_font(17, FW_BOLD);
        let f_desc = create_font(12, FW_NORMAL);
        let f_status = create_font(13, FW_BOLD);
        let f_foot = create_font(12, FW_NORMAL);

        let zh = is_zh();
        let titles = if zh { &MODULE_TITLES_ZH } else { &MODULE_TITLES_EN };
        let descs = if zh { &MODULE_DESCS_ZH } else { &MODULE_DESCS_EN };

        draw_text(
            memdc,
            f_title,
            rgb(255, 204, 102),
            if zh {
                "Fire without screen shake  ·  开火后坐与抖动控制"
            } else {
                "Fire without screen shake  ·  Recoil & Shake Control"
            },
            22,
            12,
            600,
            34,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        draw_text(
            memdc,
            f_sub,
            rgb(140, 148, 170),
            if zh {
                "作者：yuroBH  |  独立模组 · 3 个主模块可单独开关  |  修改即时保存到 FireWithoutScreenShake.ini"
            } else {
                "Author: yuroBH  |  Standalone mod · 3 toggleable modules  |  Saved to FireWithoutScreenShake.ini"
            },
            24,
            47,
            600,
            20,
            DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
        );

        fill_round_rect(memdc, 20, 74, MENU_W - 40, 1, 0, rgb(52, 56, 72));

        let selected = SELECTED.load(Ordering::Relaxed) as usize;
        for i in 0..3 {
            let row_y = 86 + (i as i32) * 54;
            let on = get_flag(i);
            if i == selected {
                fill_round_rect(memdc, 12, row_y, MENU_W - 24, 48, 8, rgb(34, 42, 62));
                fill_round_rect(memdc, 12, row_y, 4, 48, 2, rgb(255, 190, 90));
            }
            draw_text(
                memdc,
                f_row,
                rgb(255, 190, 90),
                &format!("{}", i + 1),
                24,
                row_y + 3,
                22,
                22,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            draw_text(
                memdc,
                f_row,
                rgb(240, 243, 250),
                titles[i],
                48,
                row_y + 2,
                390,
                24,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            draw_text(
                memdc,
                f_desc,
                rgb(158, 166, 188),
                descs[i],
                48,
                row_y + 25,
                400,
                18,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            let pill_bg = if on { rgb(24, 62, 40) } else { rgb(46, 46, 54) };
            let pill_fg = if on { rgb(110, 235, 140) } else { rgb(150, 150, 160) };
            fill_round_rect(memdc, MENU_W - 122, row_y + 10, 98, 28, 14, pill_bg);
            draw_text(
                memdc,
                f_status,
                pill_fg,
                if zh {
                    if on { "● 开启" } else { "○ 关闭" }
                } else if on {
                    "● ON"
                } else {
                    "○ OFF"
                },
                MENU_W - 122,
                row_y + 10,
                98,
                28,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }

        fill_round_rect(memdc, 20, MENU_H - 45, MENU_W - 40, 1, 0, rgb(52, 56, 72));
        draw_text(
            memdc,
            f_foot,
            rgb(150, 160, 184),
            if zh {
                "↑/↓ 选择    ←/→ 或 Enter 开关    1-3 快速切换    空格+T 关闭菜单"
            } else {
                "↑/↓ Select    ←/→ or Enter Toggle    1-3 Quick toggle    Space+T Close"
            },
            24,
            MENU_H - 36,
            600,
            24,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        let _ = DeleteObject(f_title);
        let _ = DeleteObject(f_sub);
        let _ = DeleteObject(f_row);
        let _ = DeleteObject(f_desc);
        let _ = DeleteObject(f_status);
        let _ = DeleteObject(f_foot);

        let _ = BitBlt(hdc, 0, 0, MENU_W, MENU_H, memdc, 0, 0, SRCCOPY);
        SelectObject(memdc, old_bmp);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(memdc);
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn fill_solid_rect(hdc: *mut c_void, x: i32, y: i32, w: i32, h: i32, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if !brush.is_null() {
            let mut rc = RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            };
            FillRect(hdc, &rc, brush);
            let _ = DeleteObject(brush);
        }
    }
}

unsafe fn paint_toast(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let memdc = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, TOAST_W, TOAST_H);
    let old_bmp = SelectObject(memdc, bmp);

    fill_solid_rect(memdc, 0, 0, TOAST_W, TOAST_H, rgb(15, 19, 28));
    fill_solid_rect(memdc, 0, 0, 6, TOAST_H, rgb(80, 220, 190));
    fill_solid_rect(memdc, 0, 0, TOAST_W, 2, rgb(54, 70, 86));
    fill_solid_rect(memdc, 0, TOAST_H - 2, TOAST_W, 2, rgb(54, 70, 86));

    let zh = is_zh();
    let f_title = create_font(if zh { 21 } else { 19 }, FW_BOLD);
    let f_hint = create_font(if zh { 26 } else { 22 }, FW_BOLD);

    draw_text(
        memdc,
        f_title,
        rgb(90, 230, 200),
        if zh {
            "Fire without screen shake 已启用 · 作者：yuroBH"
        } else {
            "Fire without screen shake enabled · Author: yuroBH"
        },
        28,
        15,
        500,
        30,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        memdc,
        f_hint,
        rgb(245, 248, 255),
        if zh {
            "按 空格 + T 打开本模组菜单"
        } else {
            "Press Space + T to open the mod menu"
        },
        28,
        46,
        510,
        34,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let _ = DeleteObject(f_title);
    let _ = DeleteObject(f_hint);

    let _ = BitBlt(hdc, 0, 0, TOAST_W, TOAST_H, memdc, 0, 0, SRCCOPY);
    SelectObject(memdc, old_bmp);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(memdc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn toast_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint_toast(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn set_toast_visible(hwnd: HWND, show: bool) {
    if show {
        InvalidateRect(hwnd, std::ptr::null(), 1);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        UpdateWindow(hwnd);
    } else {
        ShowWindow(hwnd, SW_HIDE);
    }
}

#[inline]
fn key_down(vk: u16) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

unsafe fn set_visible(hwnd: HWND, show: bool) {
    VISIBLE.store(show, Ordering::Relaxed);
    if show {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            MENU_X,
            MENU_Y,
            MENU_W,
            MENU_H,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        InvalidateRect(hwnd, std::ptr::null(), 1);
        UpdateWindow(hwnd);
    } else {
        ShowWindow(hwnd, SW_HIDE);
    }
}

unsafe fn poll_hotkeys(hwnd: HWND, prev: &mut [bool; 10]) {
    let keys: [u16; 9] = [
        VK_UP as u16,
        VK_DOWN as u16,
        VK_LEFT as u16,
        VK_RIGHT as u16,
        VK_RETURN as u16,
        VK_ESCAPE as u16,
        VK_1 as u16,
        VK_2 as u16,
        VK_3 as u16,
    ];
    let mut down = [false; 10];
    // Toggle combo: Space + T held together (rising edge only).
    down[0] = key_down(VK_SPACE as u16) && key_down(VK_T as u16);
    for (i, &vk) in keys.iter().enumerate() {
        down[i + 1] = key_down(vk);
    }
    let edge = |i: usize, prev: &[bool; 10], down: &[bool; 10]| down[i] && !prev[i];

    if edge(0, prev, &down) {
        let now = !VISIBLE.load(Ordering::Relaxed);
        set_visible(hwnd, now);
    }
    if VISIBLE.load(Ordering::Relaxed) {
        let mut changed = false;
        if edge(1, prev, &down) {
            let s = SELECTED.load(Ordering::Relaxed);
            SELECTED.store((s + 2) % 3, Ordering::Relaxed);
            changed = true;
        }
        if edge(2, prev, &down) {
            let s = SELECTED.load(Ordering::Relaxed);
            SELECTED.store((s + 1) % 3, Ordering::Relaxed);
            changed = true;
        }
        if edge(3, prev, &down) || edge(4, prev, &down) || edge(5, prev, &down) {
            let s = SELECTED.load(Ordering::Relaxed) as usize;
            toggle_flag(s);
            changed = true;
        }
        for n in 0..3 {
            if edge(7 + n, prev, &down) {
                toggle_flag(n);
                changed = true;
            }
        }
        if edge(6, prev, &down) {
            set_visible(hwnd, false);
        }
        if changed && VISIBLE.load(Ordering::Relaxed) {
            InvalidateRect(hwnd, std::ptr::null(), 1);
            UpdateWindow(hwnd);
        }
    }
    *prev = down;
}

pub fn run_menu_thread() {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = CLASS_NAME
            .get_or_init(|| wide("FWSSOverlayWindow"))
            .clone();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        let _ = RegisterClassExW(&wc);
        let title = wide("Fire without screen shake");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            MENU_X,
            MENU_Y,
            MENU_W,
            MENU_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        HWND_ATOMIC.store(hwnd as isize, Ordering::Release);
        let _ = SetLayeredWindowAttributes(hwnd, 0, 238, LWA_ALPHA);

        // Startup hint toast (hidden until the game world / local player is ready).
        let toast_class = TOAST_CLASS
            .get_or_init(|| wide("FWSSToastWindow"))
            .clone();
        let wc2 = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(toast_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: toast_class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        let _ = RegisterClassExW(&wc2);
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let toast_x = if screen_w > TOAST_W { (screen_w - TOAST_W) / 2 } else { 0 };
        let toast_title = wide("");
        let toast_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
            toast_class.as_ptr(),
            toast_title.as_ptr(),
            WS_POPUP,
            toast_x,
            72,
            TOAST_W,
            TOAST_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        if !toast_hwnd.is_null() {
            TOAST_HWND.store(toast_hwnd as isize, Ordering::Release);
            let _ = SetLayeredWindowAttributes(toast_hwnd, 0, 240, LWA_ALPHA);
            ShowWindow(toast_hwnd, SW_HIDE);
        }

        let show_initially = std::env::var_os("FWSS_SHOW_MENU").is_some();
        if show_initially {
            set_visible(hwnd, true);
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }

        let mut prev = [false; 10];
        let mut msg: MSG = std::mem::zeroed();
        loop {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == 0x0012 {
                    // WM_QUIT
                    PostQuitMessage(0);
                    return;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            poll_hotkeys(hwnd, &mut prev);

            let toast = TOAST_HWND.load(Ordering::Acquire) as HWND;
            if !toast.is_null() {
                let now = monotonic_us();
                let arm_at = TOAST_ARM_AT_US.load(Ordering::Relaxed);
                if arm_at != 0
                    && now >= arm_at
                    && !TOAST_SHOWN_ONCE.swap(true, Ordering::AcqRel)
                {
                    TOAST_ARM_AT_US.store(0, Ordering::Relaxed);
                    set_toast_visible(toast, true);
                    TOAST_HIDE_AT_US.store(now.saturating_add(TOAST_SHOW_US), Ordering::Relaxed);
                    log_line(if is_zh() {
                        "startup toast shown: 按 空格+T 打开本模组菜单"
                    } else {
                        "startup toast shown: press Space+T to open mod menu"
                    });
                }
                let hide_at = TOAST_HIDE_AT_US.load(Ordering::Relaxed);
                if hide_at != 0 && now >= hide_at {
                    set_toast_visible(toast, false);
                    TOAST_HIDE_AT_US.store(0, Ordering::Relaxed);
                }
            }
            Sleep(10);
        }
    }
}