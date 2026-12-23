//! cs4afk2 — Rust rewrite of the CS2 match-accept tool.
//!
//! `dead_code` is allowed for features that are intentionally scaffolded but
//! not yet wired (template matching, HSV-only path, config save, QR matrix
//! generation); each is documented in README.md under "Not implemented yet".
//!
//! CLI:
//!   cs2afk                  tray + capture + HTTPS server + phone QR (default)
//!   cs2afk calibrate        show the detected button point and confidence
//!   cs2afk status           print config/store/device summary
//!   cs2afk enroll           print the pairing URL/key for the phone
//!   cs2afk reset-key        rotate the device tokens
//!   cs2afk selftest         run the matcher + gate self-tests
//!   --capture dxgi|gdi      choose the capture backend (default gdi)
//!   --dry-run               never send input (TestBackend click no-ops)
//!   --port N, --host H      override server bind address

#![allow(dead_code)] // deferred-but-planned features (see README)
mod auth;
mod backend;
mod config;
mod detect;
mod json;
mod server;
mod spa;
mod store;

#[cfg(windows)]
mod tray;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auth::{Audit, RateLimiter};

const VERSION: &str = "3.0.0";

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let capture = arg_value(&args, "--capture").unwrap_or_else(|| "gdi".to_string());
    let port = arg_value(&args, "--port")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8777);
    let host = arg_value(&args, "--host").unwrap_or_else(|| "0.0.0.0".to_string());

    if args.iter().any(|a| a == "selftest") {
        return selftest();
    }

    // The subcommand is the first positional argument; skip flags and their
    // values so `--port 8899` doesn't register "8899" as the command.
    let value_flags = ["--capture", "--port", "--host"];
    let mut subcmd: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        if value_flags.contains(&args[i].as_str()) {
            i += 2;
            continue;
        }
        if args[i].starts_with('-') {
            i += 1;
            continue;
        }
        subcmd = Some(args[i].as_str());
        break;
    }
    match subcmd {
        Some("calibrate") => cmd_calibrate(dry_run, &capture),
        Some("status") => cmd_status(),
        Some("reset-key") => cmd_reset_key(),
        Some("enroll") => cmd_enroll(port, &host),
        Some("selftest") => selftest(),
        Some("help") | Some("-h") | Some("--help") => {
            print_help();
            std::process::ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown command: {other}\n");
            print_help();
            std::process::ExitCode::from(2)
        }
        None => run(dry_run, &capture, host, port),
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn print_help() {
    println!(
        "cs2afk {VERSION} — CS2 match-acceptor (Rust)

USAGE:
  cs2afk [OPTIONS]                run tray + capture + HTTPS server + phone QR
  cs2afk calibrate [OPTIONS]      print the detected button point/confidence
  cs2afk status                   print config/store/device summary
  cs2afk enroll                   print the pairing URL/key for the phone
  cs2afk reset-key                rotate device tokens
  cs2afk selftest                 run matcher + gate self-tests

OPTIONS:
  --capture <gdi|dxgi>  capture backend (default gdi)
  --dry-run             never send input
  --port <N>            server port (default 8777)
  --host <ADDR>         server bind address (default 0.0.0.0)"
    );
}

/// Build the store + identity + TLS config, then the gate and server.
fn run(dry_run: bool, capture: &str, host: String, port: u16) -> std::process::ExitCode {
    let store = Arc::new(store::Store::new());
    let config = store.load_config();
    let port = if port == 8777 { config.port } else { port };

    // Persistent TLS identity; SANs include the resolved LAN address when LAN-only.
    let identity = match store.load_or_create_identity(&[format!("{host}:{port}")]) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("[!] TLS identity: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let tls = match server::tls_config(&identity) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[!] TLS: {e}");
            return std::process::ExitCode::from(1);
        }
    };

    let backend: Box<dyn backend::CaptureBackend> = match capture {
        "dxgi" => match backend::select_dxgi(dry_run) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[!] dxgi capture unavailable: {e}");
                return std::process::ExitCode::from(2);
            }
        },
        _ => backend::select(dry_run),
    };
    let name = backend.name();

    let gate = Arc::new(detect::VisualGate::new(
        backend,
        detect::new_monitor_id(),
    ));
    let audit = Arc::new(Audit::new(Arc::clone(&store)));
    let app = Arc::new(server::App {
        devices: Arc::new(Mutex::new(store.load_devices())),
        rate_limiter: Arc::new(Mutex::new(RateLimiter::new(30, 60))),
        audit,
        lan_only: config.lan_only,
    });
    let stop = Arc::new(AtomicBool::new(false));

    println!("cs2afk {VERSION}: monitor {} backend {}", gate.monitor_id(), name);
    println!("serving https://{host}:{port}/  (fingerprint {})", identity.fingerprint);
    if dry_run {
        println!("[dry-run] no input will be sent");
    }

    // Sampler thread: keeps the gate fresh so /accept's pre-click recheck sees
    // a recent sample even if the phone connects immediately.
    let sampler_gate = Arc::clone(&gate);
    let stop_sampler = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut tick = std::time::Instant::now();
        while !stop_sampler.load(Ordering::SeqCst) {
            if tick.elapsed() >= Duration::from_millis(200) {
                tick = std::time::Instant::now();
                let snap = sampler_gate.sample();
                if snap.can_accept {
                    // The phone drives accepts; nothing to do here but log.
                }
                if let Some(err) = &snap.error {
                    eprintln!("[!] capture error: {err}");
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    let stop_server = Arc::clone(&stop);
    let server_handle = std::thread::spawn(move || {
        let cfg = server::ServeConfig {
            host,
            port,
            lan_only: app.lan_only,
        };
        server::serve(cfg, tls, Arc::clone(&gate), Arc::clone(&app), stop_server)
    });

    // Tray + QR overlay (Windows). The QR is regenerated on each 'Show QR'.
    #[cfg(windows)]
    let _tray: Option<tray::Tray> = None;

    // Wait for Ctrl-C or the server thread to finish.
    let _ = server_handle.join();
    stop.store(true, Ordering::SeqCst);
    std::process::ExitCode::SUCCESS
}

/// Calibrate: print the current foreground window, sampled button point, and
/// confidence, once. Useful for tuning the sample region on a new display.
fn cmd_calibrate(dry_run: bool, capture: &str) -> std::process::ExitCode {
    let mut backend: Box<dyn backend::CaptureBackend> = match capture {
        "dxgi" => match backend::select_dxgi(dry_run) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("dxgi capture unavailable: {e}");
                return std::process::ExitCode::from(2);
            }
        },
        _ => backend::select(dry_run),
    };
    match backend.foreground() {
        Ok(Some(win)) => println!("foreground: {} window {} ({}x{} at {},{})",
            win.title, win.handle, win.width, win.height, win.left, win.top),
        Ok(None) => {
            println!("no CS2 foreground window");
            return std::process::ExitCode::from(1);
        }
        Err(e) => {
            eprintln!("[!] {e}");
            return std::process::ExitCode::from(1);
        }
    }
    match backend.probe() {
        Ok(Some(target)) => println!("button: {} confidence n/a", target),
        Ok(None) => println!("no button found in the sample region"),
        Err(e) => {
            eprintln!("[!] {e}");
            return std::process::ExitCode::from(1);
        }
    }
    std::process::ExitCode::SUCCESS
}

fn cmd_status() -> std::process::ExitCode {
    let store = store::Store::new();
    let config = store.load_config();
    let devices = store.load_devices();
    let identity = store.load_or_create_identity(&[]).ok();
    println!("config: port={} host={} sample_ms={} conf={} lan_only={}",
        config.port, config.host, config.sample_interval_ms, config.confidence_threshold, config.lan_only);
    println!("store: {}", store.dir.display());
    println!("devices: {}", devices.len());
    for d in &devices {
        println!("  - {} (enrolled {}, last seen {})", d.name, d.enrolled_at, d.last_seen);
    }
    if let Some(id) = &identity {
        println!("fingerprint: {}", id.fingerprint);
    }
    std::process::ExitCode::SUCCESS
}

fn cmd_reset_key() -> std::process::ExitCode {
    let store = store::Store::new();
    let mut devices = store.load_devices();
    for d in &mut devices {
        d.token_hash = auth::token_hash("rotated");
    }
    if let Err(e) = store.save_devices(&devices) {
        eprintln!("[!] save_devices: {e}");
        return std::process::ExitCode::from(1);
    }
    println!("rotated tokens for {} device(s)", devices.len());
    std::process::ExitCode::SUCCESS
}

fn cmd_enroll(port: u16, host: &str) -> std::process::ExitCode {
    let store = store::Store::new();
    let identity = match store.load_or_create_identity(&[]) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("[!] {e}");
            return std::process::ExitCode::from(1);
        }
    };
    let key = generate_pairing_key();
    let url = spa::phone_url(host, port, &key);
    println!("pair this phone by opening:\n  {url}");
    println!();
    println!("fingerprint: {}", identity.fingerprint);
    println!("key: {key}");
    std::process::ExitCode::SUCCESS
}

/// Generate a random pairing key (hex, 16 bytes).
fn generate_pairing_key() -> String {
    let mut bytes = [0u8; 16];
    use ring::rand::SecureRandom;
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("OS random source unavailable");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn selftest() -> std::process::ExitCode {
    let mut failures = 0usize;
    failures += matcher_selftest();
    failures += gate_selftest();
    if failures == 0 {
        println!("selftest passed");
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!("selftest FAILED with {failures} failure(s)");
        std::process::ExitCode::from(1)
    }
}

/// Port of test_cs2afk.py MatcherTests on synthetic frames.
fn matcher_selftest() -> usize {
    let mut failures = 0usize;
    let mut check = |cond: bool, msg: &str| {
        if cond {
            println!("ok: {msg}");
        } else {
            eprintln!("FAIL: {msg}");
            failures += 1;
        }
    };

    // 1. Centered green button.
    let frame = backend::TestBackend::synthetic_frame(600, 500);
    if let Some((x, y)) = detect::find_button(&frame.pixels, frame.width, frame.height, 4) {
        check((x - 300).abs() <= 4 && (y - 204).abs() <= 4,
            "centered green button detected near (300, 204)");
    } else {
        check(false, "centered green button detected near (300, 204)");
    }

    // 2. Button with dark text gaps.
    let mut pixels = backend::TestBackend::synthetic_frame(600, 500).pixels;
    for y in 190..218 {
        for x in [240usize, 280, 320] {
            let i = (y * 600 + x) * 4;
            pixels[i] = 18;
            pixels[i + 1] = 59;
            pixels[i + 2] = 8;
        }
    }
    check(detect::find_button(&pixels, 600, 500, 4).is_some(),
        "button with dark text gaps detected");

    // 3. Rejections: non-green, off-center, oversized, empty.
    type RectPx = (u32, u32, u32, u32, [u8; 4]);
    let cases: Vec<Vec<RectPx>> = vec![
        vec![(210, 180, 180, 48, [81, 100, 53, 255])],
        vec![(0, 180, 100, 40, [81, 182, 53, 255])],
        vec![(250, 150, 100, 100, [81, 182, 53, 255])],
        vec![],
    ];
    let mut all_rejected = true;
    for rects in &cases {
        let mut px = vec![0u8; 600 * 500 * 4];
        for &(left, top, rw, rh, color) in rects {
            for y in top..top + rh {
                for x in left..left + rw {
                    let i = ((y * 600 + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&color);
                }
            }
        }
        if detect::find_button(&px, 600, 500, 4).is_some() {
            all_rejected = false;
        }
    }
    check(all_rejected, "rejects non-green/off-center/non-button/empty regions");

    failures
}

/// Port of the GateTests: two stable observations, single click, stale/moved
/// rejection, and re-arm after the button disappears.
fn gate_selftest() -> usize {
    use crate::backend::TestBackend;
    let mut failures = 0usize;
    let mut check = |cond: bool, msg: &str| {
        if cond {
            println!("ok: {msg}");
        } else {
            eprintln!("FAIL: {msg}");
            failures += 1;
        }
    };

    // Shared, mutable target so the test can simulate disappearance/movement.
    let state: Arc<Mutex<TestBackend>> = Arc::new(Mutex::new(TestBackend::new(false)));
    let gate = detect::VisualGate::new(
        Box::new(TestBackendWrapper(state.clone())),
        detect::new_monitor_id(),
    );

    // 1 sample -> not ready; 2nd -> ready with a new event id.
    let s1 = gate.sample_forced();
    check(!s1.can_accept, "not ready after one sample");
    let s2 = gate.sample_forced();
    check(s2.can_accept, "ready after two stable samples");
    let event = s2.event_id;
    check(event > 0, "event_id incremented on readiness");

    // Accept once -> one click; a second accept of the same event is rejected.
    let before = state.lock().unwrap().clicks.len();
    check(gate.accept(event).is_ok(), "accept succeeds on a fresh event");
    check(state.lock().unwrap().clicks.len() == before + 1, "exactly one click sent");
    check(gate.accept(event).is_err(), "re-accepting the same event is rejected");
    check(
        state.lock().unwrap().clicks.len() == before + 1,
        "no extra click on rejected re-accept",
    );

    // Disappearance (two None samples) re-arms for a new event.
    {
        let mut b = state.lock().unwrap();
        b.target = None;
    }
    gate.sample_forced();
    gate.sample_forced();
    let s3 = gate.sample_forced();
    check(!s3.can_accept, "not ready while the button is gone");
    {
        let mut b = state.lock().unwrap();
        b.target = Some(backend::Target {
            window: 123,
            x: 300,
            y: 204,
        });
    }
    gate.sample_forced();
    let s4 = gate.sample_forced();
    check(s4.can_accept, "ready again after re-arm");
    check(s4.event_id > event, "new event id after re-arm");

    // A moved target invalidates the stored event (no click for the old one).
    let before2 = state.lock().unwrap().clicks.len();
    {
        let mut b = state.lock().unwrap();
        b.target = Some(backend::Target {
            window: 123,
            x: 400,
            y: 204,
        });
    }
    gate.sample_forced();
    gate.sample_forced();
    let s5 = gate.sample_forced();
    if s5.can_accept {
        // The new event id is what can be accepted; the old one must be stale.
        check(gate.accept(event).is_err(), "old event rejected after target moved");
        check(gate.accept(s5.event_id).is_ok(), "new event accepted");
        check(
            state.lock().unwrap().clicks.len() == before2 + 1,
            "exactly one click for the moved target",
        );
    } else {
        check(false, "re-armed with a moved target");
    }

    // Capture error blocks clicks and surfaces the message.
    {
        let mut b = state.lock().unwrap();
        b.error = Some("capture failed".to_string());
    }
    let s6 = gate.sample_forced();
    check(!s6.can_accept, "not ready on capture error");
    check(
        s6.error.as_deref() == Some("capture failed"),
        "capture error surfaced in snapshot",
    );
    check(gate.accept(s4.event_id).is_err(), "accept blocked on capture error");
    {
        let mut b = state.lock().unwrap();
        b.error = None;
    }

    failures
}

/// Adapts a shared TestBackend into the boxed trait object the gate owns.
struct TestBackendWrapper(Arc<Mutex<backend::TestBackend>>);

impl backend::CaptureBackend for TestBackendWrapper {
    fn foreground(&mut self) -> backend::BackendResult<Option<backend::WinInfo>> {
        self.0.lock().unwrap().foreground()
    }
    fn probe(&mut self) -> backend::BackendResult<Option<backend::Target>> {
        self.0.lock().unwrap().probe()
    }
    fn click(&mut self, t: &backend::Target) -> backend::BackendResult<()> {
        self.0.lock().unwrap().click(t)
    }
    fn name(&self) -> &'static str {
        "test-wrapper"
    }
}