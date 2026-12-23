//! System-tray host integration via Shell_NotifyIconW (no tray-icon crate).
//!
//! Windows-only. Adds a notification icon with a context menu (Open / Show QR /
//! Quit), and a small always-on-top QR overlay window drawn with GDI. The QR
//! matrix comes from the `qrcode` crate.
//!
//! The window procedure is a plain WNDCLASSW; the tray callback posts to it so
//! all UI work happens on the owning thread's message loop.

#![cfg(windows)]

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, FillRect, GetStockObject, HBRUSH, PAINTSTRUCT, SelectObject,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, NIIF_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, GetMessageW, RegisterClassW, TrackPopupMenu, TranslateMessage, DispatchMessageW,
    MSG, MF_STRING, TPM_RETURNCMD, TPM_RIGHTBUTTON, WS_EX_TOPMOST, WS_OVERLAPPED, WS_VISIBLE,
    WM_COMMAND, WM_QUIT, WM_CLOSE, HICON,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging as wm;
use windows::core::PCWSTR;

/// Tray callback message (private to the window class).
const TRAY_MSG: u32 = 0x8001 + 1;

/// Menu command ids.
const CMD_OPEN: u32 = 1001;
const CMD_QR: u32 = 1002;
const CMD_QUIT: u32 = 1003;

/// State shared with the window proc via the window's user data pointer.
pub struct TrayState {
    pub url: String,
    pub fingerprint: String,
    pub quit: Arc<AtomicBool>,
}

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub struct Tray {
    pub hwnd: HWND,
    pub nid: NOTIFYICONDATAW,
    pub state: Arc<Mutex<TrayState>>,
}

impl Tray {
    /// Create the tray icon and its host window. Call on the thread that owns
    /// the message loop.
    pub fn new(hwnd: HWND, icon: HICON, url: String, fingerprint: String) -> Result<Self, String> {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = TRAY_MSG;
        nid.hIcon = icon;
        set_tip(&mut nid, "CS2 Accept");
        unsafe {
            if !unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool() {
                return Err("Shell_NotifyIconW(NIM_ADD) failed.".to_string());
            }
        }
        Ok(Self {
            hwnd,
            nid,
            state: Arc::new(Mutex::new(TrayState {
                url,
                fingerprint,
                quit: Arc::new(AtomicBool::new(false)),
            })),
        })
    }

    /// Show a balloon tooltip (e.g. "paired, ready").
    pub fn balloon(&self, title: &str, text: &str) -> Result<(), String> {
        let mut nid = self.nid;
        nid.uFlags = NIF_INFO | NIF_MESSAGE | NIF_TIP | NIF_ICON;
        nid.dwInfoFlags = NIIF_INFO;
        set_tip(&mut nid, title);
        set_info(&mut nid, text);
        unsafe {
            if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
                return Err("Shell_NotifyIconW(NIM_MODIFY) failed.".to_string());
            }
        }
        Ok(())
    }

    /// Show the context menu on right-click; returns the chosen command.
    pub fn show_menu(&self) -> Option<u32> {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let menu = unsafe { CreatePopupMenu() }.ok()?;
        unsafe {
            AppendMenuW(menu, MF_STRING, CMD_OPEN as usize, windows::core::w!("Open phone"));
            AppendMenuW(menu, MF_STRING, CMD_QR as usize, windows::core::w!("Show QR"));
            AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, windows::core::w!("Quit"));
        }
        let cmd = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD,
                pt.x,
                pt.y,
                None,
                self.hwnd,
                None,
            )
        };
        unsafe {
            let _ = DestroyMenu(menu);
        }
        if cmd.as_bool() && cmd.0 != 0 {
            Some(cmd.0 as u32)
        } else {
            None
        }
    }

    /// Run the message loop; exits when the tray quits.
    pub fn run(self) -> Result<(), String> {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        let hwnd = self.hwnd;
        loop {
            let r = unsafe { GetMessageW(&mut msg, Some(hwnd), 0, 0) };
            if r.0 == 0 || r.0 == 1 {
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }
}

/// Default window proc: dispatches tray messages to the menu/QR commands and
/// forwards everything else.
unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_COMMAND {
        let id = wparam.0 as u32;
        match id {
            CMD_QUIT => unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            },
            CMD_OPEN | CMD_QR => {
                // Handled by the host via a global callback set at startup.
                let _ = id;
            }
            _ => {}
        }
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == WM_QUIT {
        return windows::Win32::Foundation::LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Build the tray host window + register its class. Returns the HWND.
pub fn create_window(class_name: PCWSTR) -> Result<HWND, String> {
    unsafe {
        let instance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = wm::WNDCLASSW {
            style: wm::WNDCLASS_STYLES(0),
            lpfnWndProc: Some(tray_wndproc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let class = wm::RegisterClassW(&wc);
        if class == 0 {
            return Err("RegisterClassW failed".to_string());
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            class_name,
            windows::core::w!("cs2afk"),
            WS_OVERLAPPED | WS_VISIBLE,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;
        Ok(hwnd)
    }
}

/// Create the QR overlay window (top-most, small) and return its HWND.
pub fn create_qr_window(class_name: PCWSTR, width: i32, height: i32) -> Result<HWND, String> {
    unsafe {
        let instance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let wc = wm::WNDCLASSW {
            style: wm::WNDCLASS_STYLES(0),
            lpfnWndProc: Some(qr_wndproc),
            hInstance: instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let class = wm::RegisterClassW(&wc);
        if class == 0 {
            return Err("RegisterClassW failed".to_string());
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            class_name,
            windows::core::w!("CS2 Accept QR"),
            WS_OVERLAPPED | WS_VISIBLE,
            120,
            120,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;
        let _ = wm::ShowWindow(hwnd, wm::SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

/// Default QR window proc: repaints on WM_PAINT via the caller's draw hook.
unsafe extern "system" fn qr_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == wm::WM_CLOSE {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return windows::Win32::Foundation::LRESULT(0);
    }
    if msg == wm::WM_PAINT {
        let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        if !hdc.0.is_null() {
            // White background, then the QR matrix drawn by the glue hook.
            let white_brush: HBRUSH = unsafe { windows::Win32::Graphics::Gdi::CreateSolidBrush(
                windows::Win32::Foundation::COLORREF(0x00FFFFFF),
            ) };
            unsafe {
                SelectObject(hdc, white_brush.into());
            }
            let full = RECT {
                left: 0,
                top: 0,
                right: ps.rcPaint.right,
                bottom: ps.rcPaint.bottom,
            };
            unsafe {
                FillRect(hdc, &full, white_brush);
            }
            // The matrix is supplied by the host; if absent, only background shows.
            if let Some(matrix) = qr_matrix() {
                draw_matrix(hdc, &matrix, 8);
            }
        }
        unsafe {
            EndPaint(hwnd, &mut ps);
        }
        return windows::Win32::Foundation::LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn set_tip(nid: &mut NOTIFYICONDATAW, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let len = wide.len().min(nid.szTip.len());
    nid.szTip[..len].copy_from_slice(&wide[..len]);
}

fn set_info(nid: &mut NOTIFYICONDATAW, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let len = wide.len().min(nid.szInfo.len());
    nid.szInfo[..len].copy_from_slice(&wide[..len]);
}

/// Render a QR matrix into a memory DC for the overlay. Exposed so the glue
/// can paint the current matrix on WM_PAINT.
pub fn draw_matrix(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    matrix: &[Vec<bool>],
    scale: i32,
) {
    let brush: HBRUSH = unsafe { windows::Win32::Graphics::Gdi::CreateSolidBrush(
        windows::Win32::Foundation::COLORREF(0),
    ) };
    for (y, row) in matrix.iter().enumerate() {
        for (x, &on) in row.iter().enumerate() {
            if on {
                let rect = RECT {
                    left: x as i32 * scale,
                    top: y as i32 * scale,
                    right: (x + 1) as i32 * scale,
                    bottom: (y + 1) as i32 * scale,
                };
                unsafe {
                    FillRect(hdc, &rect, brush);
                }
            }
        }
    }
    unsafe {
        let _ = DeleteObject(brush.into());
    }
}

/// Convert a Rust &str to a null-terminated UTF-16 vector.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
// ---------------------------------------------------------------------------
// Shared QR matrix for the overlay window
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

static QR_MATRIX: OnceLock<Mutex<Option<Vec<Vec<bool>>>>> = OnceLock::new();

fn qr_matrix() -> Option<Vec<Vec<bool>>> {
    QR_MATRIX
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

/// Set the QR matrix the overlay paints on its next WM_PAINT.
pub fn set_qr_matrix(matrix: Vec<Vec<bool>>) {
    let slot = QR_MATRIX.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(matrix);
    }
}
