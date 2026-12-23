//! Capture backends: GDI BitBlt (faithful port of `windows_capture.py`),
//! DXGI desktop duplication, and a synthetic backend for non-Windows hosts
//! and unit tests.
//!
//! Semantics mirror the Python implementation: sample region at 20%/20% of the
//! client rect with 60% width / 55% height, same green-button matcher, same
//! pre-click foreground and point-hit checks, same error strings.

use std::fmt;

/// A sampled frame in BGRA byte order, top-down rows.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// A click target: foreground window handle plus a screen point.
#[derive(Clone)]
pub struct Target {
    pub window: usize,
    pub x: i32,
    pub y: i32,
}

/// Foreground window metadata.
#[derive(Clone)]
pub struct WinInfo {
    pub handle: usize,
    pub title: String,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "window {} at ({}, {})", self.window, self.x, self.y)
    }
}

/// Errors surface to the gate, which maps them to HTTP 503 like the Python
/// server maps OSError/RuntimeError.
pub type BackendResult<T> = Result<T, String>;

pub trait CaptureBackend: Send {
    /// Current foreground window, or `None` when it is not a usable CS2 window.
    fn foreground(&mut self) -> BackendResult<Option<WinInfo>>;
    /// Sample the screen and locate the accept button.
    /// `None` when CS2 is not foreground or no button-shaped green region is present.
    fn probe(&mut self) -> BackendResult<Option<Target>>;
    /// Click after re-verifying foreground and point hit.
    fn click(&mut self, target: &Target) -> BackendResult<()>;
    fn name(&self) -> &'static str;
}

#[cfg(windows)]
mod backend_win;
#[cfg(windows)]
pub use backend_win::{DxgiBackend, GdiBackend};

// ---------------------------------------------------------------------------
// Synthetic backend: non-Windows hosts, unit tests, --selftest
// ---------------------------------------------------------------------------

/// Deterministic synthetic backend: dark scene with a green button, matching
/// the fixtures in `test_cs2afk.py` (button at (300, 204) for a 600x500 image).
pub struct TestBackend {
    pub dry_run: bool,
    pub target: Option<Target>,
    pub clicks: Vec<Target>,
    pub error: Option<String>,
}

impl TestBackend {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            target: Some(Target {
                window: 123,
                x: 300,
                y: 204,
            }),
            clicks: Vec::new(),
            error: None,
        }
    }

    pub fn with_error(mut self, error: &str) -> Self {
        self.error = Some(error.to_string());
        self
    }

    pub fn with_target(mut self, target: Option<Target>) -> Self {
        self.target = target;
        self
    }

    /// Build a BGRA frame with a solid green button (81,182,53) in a dark scene.
    pub fn synthetic_frame(width: u32, height: u32) -> Frame {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let left = width * 35 / 100;
        let top = height * 36 / 100;
        let right = width * 65 / 100;
        let bottom = height * 46 / 100;
        for y in top..bottom {
            for x in left..right {
                let i = ((y * width + x) * 4) as usize;
                pixels[i] = 81; // B
                pixels[i + 1] = 182; // G
                pixels[i + 2] = 53; // R
                pixels[i + 3] = 255; // A
            }
        }
        Frame {
            width,
            height,
            pixels,
        }
    }
}

impl CaptureBackend for TestBackend {
    fn foreground(&mut self) -> BackendResult<Option<WinInfo>> {
        Ok(self.target.as_ref().map(|t| WinInfo {
            handle: t.window,
            title: "Counter-Strike 2".to_string(),
            left: 0,
            top: 0,
            width: 600,
            height: 500,
        }))
    }

    fn probe(&mut self) -> BackendResult<Option<Target>> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(self.target.clone())
    }

    fn click(&mut self, target: &Target) -> BackendResult<()> {
        if self.dry_run {
            return Ok(());
        }
        self.clicks.push(target.clone());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "test"
    }
}

/// Windows-aware factory. Returns the synthetic backend off Windows so the
/// crate type-checks and unit-tests on macOS/Linux CI runners.
pub fn select(dry_run: bool) -> Box<dyn CaptureBackend> {
    #[cfg(windows)]
    {
        Box::new(GdiBackend::new(dry_run))
    }
    #[cfg(not(windows))]
    {
        Box::new(TestBackend::new(dry_run))
    }
}

/// DXGI backend factory (used by `--capture dxgi` on Windows).
pub fn select_dxgi(dry_run: bool) -> BackendResult<Box<dyn CaptureBackend>> {
    #[cfg(windows)]
    {
        Ok(Box::new(DxgiBackend::new(dry_run)?))
    }
    #[cfg(not(windows))]
    {
        let _ = dry_run;
        Err("DXGI capture requires Windows.".to_string())
    }
}