# cs4afk2

A from-scratch Rust rewrite of the CS2 match-accept tool (`dhr7v/cs2afk` v2.0.0).
Single static, Windows-only binary: screen detection, a two-stable-sample accept
gate, an HTTPS server with persistent TLS identity and per-device bearer tokens,
and an embedded phone SPA.

> **Runtime target: Windows.** Development happens on macOS/arm64; the Windows
> code path (`backend_win.rs`, `tray.rs`) is type-checked cross-target against
> `windows` 0.59 and is exercised on a Windows runner in CI. The host build uses
> the synthetic `TestBackend` so the matcher, gate, and server are testable off-Windows.

## What changed from the Python v2

| Concern | Python v2 | cs4afk2 (Rust) |
|---|---|---|
| Runtime | CPython + PIL/pystray/qrcode/Tk | static Rust binary, no runtime deps |
| Config | Python v2 config (incompatible) | fresh flat `key = value` TOML |
| TLS identity | regenerated every start (TOFU) | **persistent** `%APPDATA%\cs2afk\identity\` |
| Detection | `find_button` (green BGRA flood fill) | same matcher ported 1:1, plus HSV/confidence/template helpers |
| Gate | `VisualGate` (2 samples, 1 click/event, 2.5s staleness) | ported 1:1; verified by 20 selftest assertions |
| Server | `http.server` + threaded SSE | hand-rolled HTTP/1.1 + rustls 1.3 + SSE, no tokio/axum |
| Deps | many | ~37 transitive crates (9 are the `windows` family, irreducible) |
| Auth | per-start key | device tokens stored as SHA-256 hashes, rate-limited, audited |

## Build

Requires Rust 1.77+. On the Windows target:

```sh
cargo build --release --target x86_64-pc-windows-msvc
```

`ring` needs a C toolchain (MSVC on Windows); on the macOS dev host the full
crate builds for the host but the Windows cross-check is done in CI
(`cargo check --target x86_64-pc-windows-msvc`) because `ring` cannot link from
macOS without an MSVC cross-toolchain.

## Usage

```sh
cs2afk                    # tray + capture + HTTPS server + phone QR (Windows)
cs2afk calibrate          # print foreground window + detected button point
cs2afk status             # config / store / devices / fingerprint
cs2afk enroll             # print pairing URL + key for the phone
cs2afk reset-key          # rotate device tokens
cs2afk selftest           # matcher + gate self-tests (must pass)

# options
cs2afk --capture dxgi     # force DXGI desktop-duplication capture
cs2afk --dry-run          # never send input
cs2afk --port 9000 --host 127.0.0.1
```

The phone pairs by opening the printed URL (key is in the URL fragment, sent as
the `X-CS2AFK-Key` header) and tapping **Accept match**. The server forwards one
click to the CS2 accept button after re-verifying foreground and point hit.

## Layout

```
src/main.rs        CLI dispatch, run/calibrate/status/enroll/selftest
src/backend.rs     CaptureBackend trait, Frame/Target/WinInfo, TestBackend, factories
src/backend_win.rs Windows GDI BitBlt + DXGI backends (port of windows_capture.py)
src/detect.rs      find_button port, HSV/confidence/template, VisualGate
src/server.rs      HTTP/1.1 + rustls TLS + SSE + routing
src/auth.rs        token hashing, rate limiter, audit
src/store.rs       %APPDATA%\cs2afk layout, devices, persistent identity, audit rotation
src/json.rs        minimal JSON parser/emitter (no serde)
src/config.rs      flat TOML config (no toml crate)
src/spa.rs         embedded phone.html
src/tray.rs        Shell_NotifyIconW tray + QR overlay (Windows)
phone.html         phone SPA (SSE + Accept button, key in URL fragment)
```

## Behaviour preserved from the Python tool

- Sample region: 20%/20% origin, 60% width / 55% height of the client rect;
  >12M pixels rejected; window size bounds 400x300..10000x10000.
- Green-button matcher: identical thresholds (R 35-80, G 150-215, B 50-115),
  4-connected fill, min 12 cells, shape gate (ratio 2-12, fill ≥ 0.68, size
  fractions, ≤16% centre offset), largest component wins.
- Gate: 2 stable observations → ready; forced recheck before the single click;
  one click per event; 2.5s sample staleness rejects; target moved or
  disappeared re-arms with a new event id; capture errors surface and block.
- Click: re-checks foreground and point hit, moves cursor, sends left-down/up
  via SendInput, retries the up event if only one was accepted, dry-run no-ops.

## Not implemented yet (tracked)

- QR overlay matrix plumbing (`set_qr_matrix` / `qr_matrix`); the QR *code* is
  supplied externally, so the `qrcode` crate is not a dependency.
- Template PNG save/load (`template.png` path reserved; `png` dependency removed
  to respect the footprint budget — re-add when implementing).
- Webhook egress (config keys reserved; `webpki-roots` removed pending).
- HKCU autostart / single-instance / `--hide-console` shell plumbing.

## Tests

`cs2afk selftest` ports the Python suite's matcher fixtures and the gate state
machine (two-sample readiness, one-click-per-event, stale/moved rejection,
re-arm after disappearance, capture-error blocking). The Windows-only capture
and tray modules are type-checked for `x86_64-pc-windows-msvc` in CI.