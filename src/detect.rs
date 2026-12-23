//! Button detection and the accept gate.
//!
//! `find_button` ports `windows_capture.py::find_button` 1:1 (BGRA green
//! thresholds, 4-connected flood fill, shape gate) so the synthetic fixtures
//! in `test_cs2afk.py` keep passing unchanged. On top of that, detection
//! exposes HSV and confidence scores, and `VisualGate` implements the Python
//! semantics: two stable observations, a forced recheck before the click,
//! one click per event, and a pre-click staleness check.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::backend::{CaptureBackend, Target};

/// A click point in sample-frame coordinates.
pub type Point = (i32, i32);

/// Thresholds from `windows_capture.py::find_button`.
pub const GREEN_R_MIN: u8 = 35;
pub const GREEN_R_MAX: u8 = 80;
pub const GREEN_G_MIN: u8 = 150;
pub const GREEN_G_MAX: u8 = 215;
pub const GREEN_B_MIN: u8 = 50;
pub const GREEN_B_MAX: u8 = 115;

const MIN_COMPONENT_CELLS: usize = 12;
const MIN_RATIO: f64 = 2.0;
const MAX_RATIO: f64 = 12.0;
const MIN_FILL: f64 = 0.68;
const MIN_WIDTH_FRAC: f64 = 0.10;
const MAX_WIDTH_FRAC: f64 = 0.75;
const MIN_HEIGHT_FRAC: f64 = 0.02;
const MAX_HEIGHT_FRAC: f64 = 0.22;
const MAX_CENTER_OFFSET_FRAC: f64 = 0.16;

/// True when a BGRA pixel falls in the "solid green button" band.
#[inline]
pub fn is_green(b: u8, g: u8, r: u8) -> bool {
    (GREEN_R_MIN..=GREEN_R_MAX).contains(&r)
        && (GREEN_G_MIN..=GREEN_G_MAX).contains(&g)
        && (GREEN_B_MIN..=GREEN_B_MAX).contains(&b)
}

/// HSV hue (0..360), saturation and value from 0..255 channels.
pub fn hsv(b: u8, g: u8, r: u8) -> (f64, f64, f64) {
    let r = r as f64 / 255.0;
    let g = g as f64 / 255.0;
    let b = b as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let hue = if delta == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / delta) % 6.0)
    } else if max == g {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let hue = if hue < 0.0 { hue + 360.0 } else { hue };
    (hue, if max == 0.0 { 0.0 } else { delta / max }, max)
}

/// HSV green test used by the HSV variant of the detector.
pub fn is_green_hsv(b: u8, g: u8, r: u8) -> bool {
    let (h, s, v) = hsv(b, g, r);
    (100.0..=140.0).contains(&h) && s >= 0.35 && v >= 0.25
}

/// 4-connected flood fill over the sampled grid; returns the largest
/// component's cell count and bounding box in sampled cells.
fn largest_component(mask: &[bool], cols: usize, rows: usize) -> Option<(usize, i32, i32, i32, i32)> {
    let mut visited = vec![false; cols * rows];
    let mut best: Option<(usize, i32, i32, i32, i32)> = None;
    for start in 0..cols * rows {
        if !mask[start] || visited[start] {
            continue;
        }
        let mut stack = vec![start];
        visited[start] = true;
        let mut count = 0usize;
        let mut min_x = i32::MAX;
        let mut max_x = i32::MIN;
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        while let Some(cell) = stack.pop() {
            let x = cell % cols;
            let y = cell / cols;
            count += 1;
            min_x = min_x.min(x as i32);
            max_x = max_x.max(x as i32);
            min_y = min_y.min(y as i32);
            max_y = max_y.max(y as i32);
            let up = if y > 0 { cell - cols } else { usize::MAX };
            let down = if y + 1 < rows { cell + cols } else { usize::MAX };
            let left = if x > 0 { cell - 1 } else { usize::MAX };
            let right = if x + 1 < cols { cell + 1 } else { usize::MAX };
            for nb in [left, right, up, down] {
                if nb != usize::MAX && mask[nb] && !visited[nb] {
                    visited[nb] = true;
                    stack.push(nb);
                }
            }
        }
        if best.as_ref().map(|(b, ..)| count > *b).unwrap_or(true) {
            best = Some((count, min_x, min_y, max_x, max_y));
        }
    }
    best
}

fn build_mask(pixels: &[u8], width: u32, height: u32, step: u32) -> Vec<bool> {
    let cols = (width / step) as usize + 1;
    let rows = (height / step) as usize + 1;
    let mut mask = vec![false; cols * rows];
    for (my, y) in (0..height as usize).step_by(step as usize).enumerate() {
        for (mx, x) in (0..width as usize).step_by(step as usize).enumerate() {
            let i = (y * width as usize + x) * 4;
            if i + 2 < pixels.len() {
                mask[my * cols + mx] = is_green(pixels[i], pixels[i + 1], pixels[i + 2]);
            }
        }
    }
    mask
}

/// Port of `windows_capture.py::find_button`.
///
/// Samples every `step` pixels, builds a green mask, flood-fills 4-connected
/// components, keeps the largest component passing the shape gate, and returns
/// its centre in frame coordinates (or `None`).
pub fn find_button(pixels: &[u8], width: u32, height: u32, step: u32) -> Option<Point> {
    if width == 0 || height == 0 || step == 0 {
        return None;
    }
    let cols = (width / step) as usize + 1;
    let rows = (height / step) as usize + 1;
    let mask = build_mask(pixels, width, height, step);
    let (count, left, top, right, bottom) = largest_component(&mask, cols, rows)?;
    let columns = right - left + 1;
    let rows_cells = bottom - top + 1;
    let ratio = columns as f64 / rows_cells as f64;
    let fill = count as f64 / (columns * rows_cells) as f64;
    let center_x = (left + right) as f64 * step as f64 / 2.0;
    let center_y = (top + bottom) as f64 * step as f64 / 2.0;
    let w = width as f64;
    let h = height as f64;
    let ok = (MIN_RATIO..=MAX_RATIO).contains(&ratio)
        && fill >= MIN_FILL
        && (w * MIN_WIDTH_FRAC..=w * MAX_WIDTH_FRAC)
            .contains(&(columns as f64 * step as f64))
        && (h * MIN_HEIGHT_FRAC..=h * MAX_HEIGHT_FRAC)
            .contains(&(rows_cells as f64 * step as f64))
        && (center_x - w / 2.0).abs() <= w * MAX_CENTER_OFFSET_FRAC;
    if !ok {
        return None;
    }
    Some((center_x.round() as i32, center_y.round() as i32))
}

/// Detection result with a 0..1 confidence for the confidence gate:
/// fill ratio scaled by how button-like the aspect ratio is.
pub struct Detection {
    pub point: Point,
    pub confidence: f64,
}

pub fn detect(pixels: &[u8], width: u32, height: u32, step: u32) -> Option<Detection> {
    let point = find_button(pixels, width, height, step)?;
    let cols = (width / step) as usize + 1;
    let rows = (height / step) as usize + 1;
    let mask = build_mask(pixels, width, height, step);
    let (count, left, top, right, bottom) = largest_component(&mask, cols, rows)?;
    let columns = right - left + 1;
    let rows_cells = bottom - top + 1;
    if columns == 0 || rows_cells == 0 {
        return None;
    }
    let fill = count as f64 / (columns * rows_cells) as f64;
    let ratio = columns as f64 / rows_cells as f64;
    let shape = if (MIN_RATIO..=MAX_RATIO).contains(&ratio) {
        1.0
    } else {
        0.0
    };
    let confidence = (fill * shape).clamp(0.0, 1.0);
    Some(Detection { point, confidence })
}

/// Template match score: mean absolute difference between a template and the
/// frame region, normalised to 0..1 (0 = identical). Used when a template is
/// supplied by the store (`template.png`).
#[allow(clippy::too_many_arguments)]
pub fn template_score(
    frame: &[u8],
    fw: u32,
    fh: u32,
    tx: u32,
    ty: u32,
    tw: u32,
    th: u32,
    template: &[u8],
) -> f64 {
    if tw == 0 || th == 0 || fw == 0 || fh == 0 {
        return 1.0;
    }
    let (tw, th) = (tw as usize, th as usize);
    let (fw, fh) = (fw as usize, fh as usize);
    let (tx, ty) = (tx as usize, ty as usize);
    let mut diff = 0u64;
    let mut n = 0u64;
    for y in 0..th {
        for x in 0..tw {
            let fx = tx + (x * fw) / tw;
            let fy = ty + (y * fh) / th;
            if fx >= fw || fy >= fh {
                continue;
            }
            let fi = (fy * fw + fx) * 4;
            let ti = (y * tw + x) * 4;
            if fi + 3 < frame.len() && ti + 3 < template.len() {
                for c in 0..3 {
                    diff += (frame[fi + c] as i32 - template[ti + c] as i32).unsigned_abs() as u64;
                }
                n += 1;
            }
        }
    }
    if n == 0 {
        return 1.0;
    }
    (diff as f64 / (n * 3) as f64 / 255.0).min(1.0)
}

// ---------------------------------------------------------------------------
// VisualGate
// ---------------------------------------------------------------------------

const MIN_SAMPLE_INTERVAL_MS: u64 = 750;
const MAX_SAMPLE_AGE_SECS: f64 = 2.5;
const SAME_TARGET_TOLERANCE: i32 = 20;

pub fn same_target(a: &Target, b: &Target) -> bool {
    a.window == b.window
        && (a.x - b.x).abs() <= SAME_TARGET_TOLERANCE
        && (a.y - b.y).abs() <= SAME_TARGET_TOLERANCE
}

struct GateState {
    monitor_id: String,
    event_id: u32,
    last_sample: Option<Instant>,
    target: Option<Target>,
    confirmations: u32,
    absent_samples: u32,
    ready: bool,
    consumed: bool,
    error: Option<String>,
}

/// Snapshot returned to the phone/HTTP layer (keys match the Python server).
pub struct Snapshot {
    pub monitor: &'static str,
    pub error: Option<String>,
    pub monitor_id: String,
    pub event_id: u32,
    pub can_accept: bool,
}

impl Snapshot {
    fn from(state: &GateState) -> Snapshot {
        Snapshot {
            monitor: if state.error.is_some() { "error" } else { "watching" },
            error: state.error.clone(),
            monitor_id: state.monitor_id.clone(),
            event_id: state.event_id,
            can_accept: state.ready && !state.consumed && state.target.is_some(),
        }
    }
}

/// Mirror of `cs2afk.py::VisualGate`, wired to a capture backend so `accept`
/// can force a pre-click recheck.
pub struct VisualGate {
    inner: Mutex<GateState>,
    last_request: Mutex<Instant>,
    backend: Mutex<Box<dyn CaptureBackend>>,
}

impl VisualGate {
    pub fn new(backend: Box<dyn CaptureBackend>, monitor_id: String) -> Self {
        Self {
            inner: Mutex::new(GateState {
                monitor_id,
                event_id: 0,
                last_sample: None,
                target: None,
                confirmations: 0,
                absent_samples: 0,
                ready: false,
                consumed: false,
                error: None,
            }),
            last_request: Mutex::new(Instant::now() - Duration::from_secs(1)),
            backend: Mutex::new(backend),
        }
    }

    pub fn monitor_id(&self) -> String {
        self.inner.lock().unwrap().monitor_id.clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.inner.lock().unwrap();
        Snapshot::from(&state)
    }

    /// One observation, throttled to MIN_SAMPLE_INTERVAL_MS.
    pub fn sample(&self) -> Snapshot {
        let now = Instant::now();
        if now.duration_since(*self.last_request.lock().unwrap())
            < Duration::from_millis(MIN_SAMPLE_INTERVAL_MS)
        {
            return self.snapshot();
        }
        self.sample_inner(now)
    }

    /// Unthrottled observation, for tests and manual calibration.
    pub fn sample_forced(&self) -> Snapshot {
        self.sample_inner(Instant::now())
    }

    fn sample_inner(&self, now: Instant) -> Snapshot {
        *self.last_request.lock().unwrap() = now;

        let probe = {
            let mut backend = self.backend.lock().unwrap();
            backend.probe()
        };
        let mut state = self.inner.lock().unwrap();
        match probe {
            Ok(Some(target)) => {
                state.error = None;
                state.last_sample = Some(now);
                let same = state
                    .target
                    .as_ref()
                    .map(|t| same_target(t, &target))
                    .unwrap_or(false);
                if same {
                    state.confirmations += 1;
                } else {
                    state.target = Some(target);
                    state.confirmations = 1;
                    state.ready = false;
                }
                if state.confirmations >= 2 && !state.consumed {
                    state.event_id += 1;
                    state.ready = true;
                }
            }
            Ok(None) => {
                state.absent_samples += 1;
                if state.absent_samples >= 2 {
                    state.consumed = false;
                    state.target = None;
                    state.confirmations = 0;
                    state.ready = false;
                } else if state.consumed {
                    state.ready = false;
                }
            }
            Err(error) => {
                state.error = Some(error);
                state.target = None;
                state.confirmations = 0;
                state.ready = false;
                state.absent_samples = 0;
            }
        }
        Snapshot::from(&state)
    }

    /// Attempt the one-click accept for `event_id`, re-verifying target and
    /// freshness immediately before clicking.
    pub fn accept(&self, event_id: u32) -> Result<(), String> {
        let (target, last) = {
            let state = self.inner.lock().unwrap();
            if !state.ready || state.event_id != event_id || state.target.is_none() {
                return Err("The detected button is no longer available.".to_string());
            }
            let target = state.target.clone().unwrap();
            let last = state.last_sample.ok_or("The detected button is no longer available.")?;
            (target, last)
        };
        if Instant::now().duration_since(last).as_secs_f64() > MAX_SAMPLE_AGE_SECS {
            return Err("The detected button is no longer available.".to_string());
        }
        // Forced recheck: one fresh sample must agree with the stored target.
        let fresh = {
            let mut backend = self.backend.lock().unwrap();
            backend.probe()?
        };
        match fresh {
            Some(t) if same_target(&t, &target) => {}
            _ => return Err("The detected button is no longer available.".to_string()),
        }
        {
            let mut backend = self.backend.lock().unwrap();
            backend.click(&target)?;
        }
        let mut state = self.inner.lock().unwrap();
        state.consumed = true;
        state.ready = false;
        state.confirmations = 0;
        Ok(())
    }
}

/// Deterministic id used by the JSON snapshot; monitors are per-instance.
pub fn new_monitor_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!("{:016x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}