//! Windows-only capture implementations: GDI BitBlt and DXGI desktop
//! duplication. Port of `windows_capture.py` with identical semantics,
//! sample geometry, and error strings.
//!
//! The port mirrors the Python exactly: sample region at 20%/20% of the
//! client rect with 60% width / 55% height, same green-button matcher, same
//! pre-click foreground and point-hit checks.

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    IDXGISurface1, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_11_0, D3D_DRIVER_TYPE_HARDWARE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_FLAG, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC,
    DeleteObject, GetDC, GetDIBits, HGDIOBJ, HBITMAP, HDC, ReleaseDC, SRCCOPY,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClientRect, GetForegroundWindow, GetWindowTextW, IsIconic, SetCursorPos,
    WindowFromPoint, GA_ROOT,
};

use crate::backend::{BackendResult, CaptureBackend, Frame, Target, WinInfo};

const CS2_TITLE: &str = "Counter-Strike 2";
const MIN_WIDTH: i32 = 400;
const MIN_HEIGHT: i32 = 300;
const MAX_DIMENSION: i32 = 10_000;
const MAX_SAMPLE_PIXELS: u64 = 12_000_000;

fn title_of(hwnd: windows::Win32::Foundation::HWND) -> BackendResult<String> {
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        return Ok(String::new());
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(len as usize);
    Ok(String::from_utf16_lossy(&buf[..end]))
}

fn foreground_window() -> BackendResult<Option<WinInfo>> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() || unsafe { IsIconic(hwnd) }.as_bool() {
        return Ok(None);
    }
    let title = title_of(hwnd)?;
    if title != CS2_TITLE {
        return Ok(None);
    }
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) }.map_err(|e| format!("GetClientRect failed: {e}"))?;
    let mut origin = POINT { x: 0, y: 0 };
    if !unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin) }.as_bool() {
        return Err("Unable to locate the CS2 window.".to_string());
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width < MIN_WIDTH
        || height < MIN_HEIGHT
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
    {
        return Err("Unsupported CS2 window dimensions.".to_string());
    }
    Ok(Some(WinInfo {
        handle: hwnd.0 as usize,
        title,
        left: origin.x,
        top: origin.y,
        width,
        height,
    }))
}

/// 20%/20% origin, 60%/55% size, all in window coordinates.
fn sample_rect(win: &WinInfo) -> (i32, i32, i32, i32) {
    let left = win.left + win.width * 20 / 100;
    let top = win.top + win.height * 20 / 100;
    let width = win.width * 60 / 100;
    let height = win.height * 55 / 100;
    (left, top, width, height)
}

fn point_is_game(window: usize, x: i32, y: i32) -> bool {
    let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
    if hwnd.0.is_null() {
        return false;
    }
    unsafe { GetAncestor(hwnd, GA_ROOT) }.0 as usize == window
}

/// Shared post-processing: re-check foreground, build the target, verify the
/// point hits CS2. Returns `None` when the window is no longer foreground.
fn find_target(frame: &Frame, win: &WinInfo, left: i32, top: i32) -> Option<Target> {
    let step = 3.max(win.height as u32 / 180);
    let point = crate::detect::find_button(&frame.pixels, frame.width, frame.height, step)?;
    if unsafe { GetForegroundWindow() }.0 as usize != win.handle {
        return None;
    }
    let target = Target {
        window: win.handle,
        x: left + point.0,
        y: top + point.1,
    };
    point_is_game(win.handle, target.x, target.y).then_some(target)
}

/// BitBlt + GetDIBits port of `windows_capture.py::_capture`, returning BGRA
/// top-down pixels (negative height in the DIB header yields top-down order).
pub fn capture_region(
    hdc_screen: HDC,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> BackendResult<Frame> {
    let dc = unsafe { CreateCompatibleDC(Some(hdc_screen)) };
    if dc.0.is_null() {
        return Err("Unable to allocate the screen sample.".to_string());
    }
    let mut result: BackendResult<Frame> = Err("Unable to allocate the screen sample.".to_string());
    let mut bitmap: Option<HBITMAP> = None;
    let mut old: Option<HGDIOBJ> = None;

    let bmp = unsafe { CreateCompatibleBitmap(hdc_screen, width, height) };
    if !bmp.0.is_null() {
        bitmap = Some(bmp);
        let selected = unsafe { windows::Win32::Graphics::Gdi::SelectObject(dc, bmp.into()) };
        if !selected.0.is_null() && selected.0 != (-1isize) as *mut core::ffi::c_void {
            old = Some(selected);
            let bitblt = unsafe { BitBlt(dc, 0, 0, width, height, Some(hdc_screen), x, y, SRCCOPY) };
            match bitblt {
                Ok(()) => {
                    let mut info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: width,
                            biHeight: -height,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: 0,
                            biSizeImage: 0,
                            biXPelsPerMeter: 0,
                            biYPelsPerMeter: 0,
                            biClrUsed: 0,
                            biClrImportant: 0,
                        },
                        bmiColors: [Default::default(); 1],
                    };
                    let mut pixels = vec![0u8; (width * height * 4) as usize];
                    let lines = unsafe {
                        GetDIBits(
                            dc,
                            bmp,
                            0,
                            height as u32,
                            Some(pixels.as_mut_ptr() as *mut core::ffi::c_void),
                            &mut info,
                            windows::Win32::Graphics::Gdi::DIB_RGB_COLORS,
                        )
                    };
                    result = if lines == height as i32 {
                        Ok(Frame {
                            width: width as u32,
                            height: height as u32,
                            pixels,
                        })
                    } else {
                        Err("Unable to decode the screen sample.".to_string())
                    };
                }
                Err(_) => result = Err("Unable to read the screen sample.".to_string()),
            }
        } else {
            result = Err("Unable to select the screen sample.".to_string());
        }
    }

    if let Some(old) = old {
        unsafe {
            windows::Win32::Graphics::Gdi::SelectObject(dc, old.into());
        }
    }
    if let Some(bitmap) = bitmap {
        unsafe {
            let _ = DeleteObject(bitmap.into());
        }
    }
    unsafe {
        let _ = DeleteDC(dc);
    }
    result
}

fn click_mouse(target: &Target, dry_run: bool) -> BackendResult<()> {
    if dry_run {
        return Ok(());
    }
    unsafe { SetCursorPos(target.x, target.y) }
        .map_err(|_| "Windows could not move the cursor.".to_string())?;
    if unsafe { GetForegroundWindow() }.0 as usize != target.window
        || !point_is_game(target.window, target.x, target.y)
    {
        return Err("CS2 lost focus before the click.".to_string());
    }
    let down: INPUT = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_LEFTDOWN,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let up: INPUT = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_LEFTUP,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::SendInput(
        &[down, up],
        std::mem::size_of::<INPUT>() as i32,
    ) };
    if sent != 2 {
        if sent == 1 {
            unsafe {
                windows::Win32::UI::Input::KeyboardAndMouse::SendInput(
                    std::slice::from_ref(&up),
                    std::mem::size_of::<INPUT>() as i32,
                );
            }
        }
        return Err(format!("Windows accepted {sent} of 2 mouse events."));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GDI backend (faithful port of windows_capture.py)
// ---------------------------------------------------------------------------

pub struct GdiBackend {
    pub dry_run: bool,
}

impl GdiBackend {
    pub fn new(dry_run: bool) -> Self {
        Self { dry_run }
    }
}

impl CaptureBackend for GdiBackend {
    fn foreground(&mut self) -> BackendResult<Option<WinInfo>> {
        foreground_window()
    }

    fn probe(&mut self) -> BackendResult<Option<Target>> {
        let Some(win) = foreground_window()? else {
            return Ok(None);
        };
        let (left, top, width, height) = sample_rect(&win);
        if (width as u64) * (height as u64) > MAX_SAMPLE_PIXELS {
            return Err("The CS2 window is too large to sample safely.".to_string());
        }
        let screen = unsafe { GetDC(None) };
        if screen.0.is_null() {
            return Err("Unable to access the screen.".to_string());
        }
        let frame = capture_region(screen, left, top, width, height);
        unsafe {
            ReleaseDC(None, screen);
        }
        Ok(find_target(&frame?, &win, left, top))
    }

    fn click(&mut self, target: &Target) -> BackendResult<()> {
        if unsafe { GetForegroundWindow() }.0 as usize != target.window
            || !point_is_game(target.window, target.x, target.y)
        {
            return Err("CS2 is no longer the foreground window at the target.".to_string());
        }
        click_mouse(target, self.dry_run)
    }

    fn name(&self) -> &'static str {
        "gdi"
    }
}

// ---------------------------------------------------------------------------
// DXGI backend (desktop duplication of the primary output)
// ---------------------------------------------------------------------------

pub struct DxgiBackend {
    pub dry_run: bool,
    duplication: Option<IDXGIOutputDuplication>,
    output_left: i32,
    output_top: i32,
    output_width: i32,
    output_height: i32,
}

impl DxgiBackend {
    pub fn new(dry_run: bool) -> BackendResult<Self> {
        unsafe {
            let factory = CreateDXGIFactory1::<
                windows::Win32::Graphics::Dxgi::IDXGIFactory1,
            >()
            .map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
            let adapter: IDXGIAdapter1 = factory
                .EnumAdapters1(0)
                .map_err(|e| format!("EnumAdapters1 failed: {e}"))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs failed: {e}"))?;
            let output1: IDXGIOutput1 = output.cast().map_err(|e| format!("cast IDXGIOutput1 failed: {e}"))?;
            let desc = output1
                .GetDesc()
                .map_err(|e| format!("GetDesc failed: {e}"))?;
            let mut device: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                7, // D3D11_SDK_VERSION
                Some(&mut device),
                None,
                None,
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            let device = device.ok_or("D3D11 device was not created.")?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput failed: {e}"))?;
            Ok(Self {
                dry_run,
                duplication: Some(duplication),
                output_left: desc.DesktopCoordinates.left,
                output_top: desc.DesktopCoordinates.top,
                output_width: desc.DesktopCoordinates.right - desc.DesktopCoordinates.left,
                output_height: desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top,
            })
        }
    }

    fn acquire_frame(&mut self) -> BackendResult<Frame> {
        let duplication = self
            .duplication
            .as_mut()
            .ok_or("Desktop duplication is not initialized.")?;
        let mut info: DXGI_OUTDUPL_FRAME_INFO = unsafe { std::mem::zeroed() };
        let mut resource: Option<IDXGIResource> = None;
        unsafe { duplication.AcquireNextFrame(0, &mut info, &mut resource) }
            .map_err(|e| format!("AcquireNextFrame failed: {e}"))?;
        let resource = resource.ok_or("No frame resource acquired.")?;
        let surface: IDXGISurface1 = resource.cast().map_err(|e| format!("cast IDXGISurface1 failed: {e}"))?;
        let dc = unsafe { surface.GetDC(false) }.map_err(|e| format!("GetDC failed: {e}"))?;
        let result = capture_region(dc, 0, 0, self.output_width, self.output_height);
        unsafe {
            ReleaseDC(None, dc);
        }
        unsafe { duplication.ReleaseFrame() }.map_err(|e| e.to_string())?;
        result
    }
}

impl CaptureBackend for DxgiBackend {
    fn foreground(&mut self) -> BackendResult<Option<WinInfo>> {
        foreground_window()
    }

    fn probe(&mut self) -> BackendResult<Option<Target>> {
        let Some(win) = foreground_window()? else {
            return Ok(None);
        };
        if self.output_width <= 0 || self.output_height <= 0 {
            return Err("Unable to read the screen sample.".to_string());
        }
        if win.left < self.output_left
            || win.top < self.output_top
            || win.left + win.width > self.output_left + self.output_width
            || win.top + win.height > self.output_top + self.output_height
        {
            return Ok(None);
        }
        let full = self.acquire_frame()?;
        let left = win.left - self.output_left + win.width * 20 / 100;
        let top = win.top - self.output_top + win.height * 20 / 100;
        let width = win.width * 60 / 100;
        let height = win.height * 55 / 100;
        if (width as u64) * (height as u64) > MAX_SAMPLE_PIXELS {
            return Err("The CS2 window is too large to sample safely.".to_string());
        }
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for row in 0..height {
            let start = ((top + row) as usize * full.width as usize + left as usize) * 4;
            let end = start + (width * 4) as usize;
            pixels.extend_from_slice(&full.pixels[start..end]);
        }
        let sample = Frame {
            width: width as u32,
            height: height as u32,
            pixels,
        };
        Ok(find_target(&sample, &win, left, top))
    }

    fn click(&mut self, target: &Target) -> BackendResult<()> {
        GdiBackend::new(self.dry_run).click(target)
    }

    fn name(&self) -> &'static str {
        "dxgi"
    }
}