//! Minimal HTTP/1.1 + TLS server over std threads (no tokio/axum).
//!
//! Routes:
//!   GET  /           phone SPA (embedded)
//!   GET  /status     JSON gate snapshot (bearer token)
//!   POST /accept     {"event_id":N} -> one click (bearer token)
//!   GET  /events     SSE stream (bearer token); sends the current snapshot
//!                   and keeps the connection open until the phone reconnects.
//!
//! Mirrors cs2afk.py's Handler: 409 for ValueError (stale/invalid event),
//! 503 for capture errors, 401 for bad/missing tokens, 429 when rate limited.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;

use crate::auth::{authenticate, Audit, RateLimiter};
use crate::detect::VisualGate;
use crate::json::{self, Value};

pub struct ServeConfig {
    pub host: String,
    pub port: u16,
    pub lan_only: bool,
}

pub struct App {
    pub devices: Arc<Mutex<Vec<crate::store::Device>>>,
    pub rate_limiter: Arc<Mutex<RateLimiter>>,
    pub audit: Arc<Audit>,
    pub lan_only: bool,
}

fn json_response(status: u16, body: &str) -> String {
    let reason = match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        409 => "Conflict",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "OK",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn snapshot_json(gate: &VisualGate) -> String {
    let snap = gate.snapshot();
    json::stringify(&json::Value::Obj(vec![
        ("monitor".into(), json::Value::Str(snap.monitor.into())),
        ("monitor_id".into(), json::Value::Str(snap.monitor_id)),
        ("event_id".into(), json::Value::Num(snap.event_id as f64)),
        ("can_accept".into(), json::Value::Bool(snap.can_accept)),
        (
            "error".into(),
            snap.error.map(|e| json::Value::Str(e)).unwrap_or(json::Value::Null),
        ),
    ]))
}

fn sse(data: &str) -> String {
    format!("data: {data}\n\n")
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn bearer(headers: &[(String, String)]) -> Option<String> {
    header(headers, "x-cs2afk-key").map(|s| s.to_string()).or_else(|| {
        header(headers, "authorization").map(|a| {
            a.strip_prefix("Bearer ")
                .or_else(|| a.strip_prefix("bearer "))
                .unwrap_or(a)
                .to_string()
        })
    })
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn req_method_is_bodyless(method: &str) -> bool {
    method == "GET" || method == "HEAD"
}

fn read_request<R: Read>(reader: &mut BufReader<R>) -> Option<Request> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    // GET/HEAD have no body; only require content-length when present or
    // when the method implies a body.
    let len = match header(&headers, "content-length") {
        Some(v) => v.parse::<usize>().ok()?,
        None => {
            if req_method_is_bodyless(&method) {
                0
            } else {
                return None;
            }
        }
    };
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

fn handle<S: Read + Write>(
    stream: &mut S,
    tls_cfg_note: &str,
    gate: &Arc<VisualGate>,
    app: &App,
) -> std::io::Result<()> {
    let _ = tls_cfg_note;
    let mut reader = BufReader::new(&mut *stream);
    let Some(req) = read_request(&mut reader) else {
        return Ok(());
    };
    let token = bearer(&req.headers);

    let unauthorized = |writer: &mut S| -> std::io::Result<()> {
        writer.write_all(json_response(401, "{\"error\":\"missing or invalid token\"}").as_bytes())
    };

    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        let body = crate::spa::INDEX_HTML;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return writer_write(stream, resp.as_bytes());
    }

    if req.method == "GET" && req.path == "/status" {
        let Some(token) = token else {
            return unauthorized(stream);
        };
        let devices = app.devices.lock().unwrap();
        if authenticate(&devices, &token).is_none() {
            return unauthorized(stream);
        }
        let body = snapshot_json(gate);
        return writer_write(stream, json_response(200, &body).as_bytes());
    }

    if req.method == "GET" && req.path == "/events" {
        let Some(token) = token else {
            return unauthorized(stream);
        };
        let devices = app.devices.lock().unwrap();
        if authenticate(&devices, &token).is_none() {
            return unauthorized(stream);
        }
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).ok();
        stream.write_all(sse(&snapshot_json(gate)).as_bytes()).ok();
        // Hold the stream open briefly; the phone reconnects on close.
        let _ = stream.flush();
        return Ok(());
    }

    if req.method == "POST" && req.path == "/accept" {
        let Some(token) = token else {
            return unauthorized(stream);
        };
        let device = {
            let devices = app.devices.lock().unwrap();
            match authenticate(&devices, &token) {
                Some(d) => d.clone(),
                None => return unauthorized(stream),
            }
        };
        let allowed = {
            let mut rl = app.rate_limiter.lock().unwrap();
            rl.allow(&device.name)
        };
        if !allowed {
            app.audit.log("rate_limited", &device.name);
            return writer_write(
                stream,
                json_response(429, "{\"error\":\"rate limited\"}").as_bytes(),
            );
        }
        let req: Value = match json::parse(&String::from_utf8_lossy(&req.body)) {
            Ok(v) => v,
            Err(e) => {
                return writer_write(
                    stream,
                    json_response(400, &format!("{{\"error\":\"invalid json: {e}\"}}")).as_bytes(),
                );
            }
        };
        let event_id = req.get("event_id").and_then(|v| v.as_i64()).unwrap_or(-1) as u32;
        return match gate.accept(event_id) {
            Ok(()) => {
                app.audit.log("accept", &format!("{} event={event_id}", device.name));
                let ok = json::stringify(&json::Value::Obj(vec![("ok".into(), json::Value::Bool(true))]));
                writer_write(stream, json_response(200, &ok).as_bytes())
            }
            Err(e) => {
                let code = if e == "The detected button is no longer available." {
                    409
                } else {
                    503
                };
                let body = json::stringify(&json::Value::Obj(vec![("error".into(), json::Value::Str(e))]));
                writer_write(stream, json_response(code, &body).as_bytes())
            }
        };
    }

    writer_write(stream, json_response(404, "{\"error\":\"not found\"}").as_bytes())
}

fn writer_write<S: Write>(stream: &mut S, bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes)
}

/// PEM/DER helpers shared with the TLS layer.
pub mod pem {
    /// Base64-decode a PEM body (RFC 4648, no line wrapping assumptions).
    pub fn decode_body(pem: &str, label: &str) -> Option<Vec<u8>> {
        let mut body = String::new();
        let mut in_block = false;
        for line in pem.lines() {
            if line.trim_start().starts_with(&format!("-----BEGIN {label}")) {
                in_block = true;
                continue;
            }
            if line.trim_start().starts_with(&format!("-----END {label}")) {
                in_block = false;
                continue;
            }
            if in_block {
                body.push_str(line.trim());
            }
        }
        if body.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(body.len() / 4 * 3);
        let mut buf: u32 = 0;
        let mut bits = 0;
        for &c in body.as_bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                _ => continue,
            };
            buf = (buf << 6) | v as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        Some(out)
    }

    pub fn cert_der(pem: &str) -> Option<Vec<u8>> {
        decode_body(pem, "CERTIFICATE")
    }

    pub fn key_der(pem: &str) -> Option<Vec<u8>> {
        // PKCS#8 "PRIVATE KEY" or "PRIVATE KEY" with RSA/EC labels.
        decode_body(pem, "PRIVATE KEY")
            .or_else(|| decode_body(pem, "EC PRIVATE KEY"))
            .or_else(|| decode_body(pem, "RSA PRIVATE KEY"))
    }
}

/// Build a rustls server config from the store identity's PEMs.
#[allow(deprecated)]
pub fn tls_config(identity: &crate::store::Identity) -> Result<Arc<ServerConfig>, String> {
    let cert = pem::cert_der(&identity.cert_pem).ok_or("bad cert PEM")?;
    let key = pem::key_der(&identity.key_pem).ok_or("bad key PEM")?;
    let certs = vec![CertificateDer::from(cert)];
    let key = PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(key));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions().map_err(|e| format!("rustls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("rustls cert/key: {e}"))?;
    Ok(Arc::new(config))
}

/// Run the TLS server until `stop` is set. Each connection gets a thread with
/// a 30s read timeout; the phone reconnects instead of holding sockets.
pub fn serve(
    cfg: ServeConfig,
    tls: Arc<ServerConfig>,
    gate: Arc<VisualGate>,
    app: Arc<App>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = std::net::TcpListener::bind(&addr)?;
    for stream in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let tls = tls.clone();
        let gate = Arc::clone(&gate);
        let app = Arc::clone(&app);
        let _ = std::thread::spawn(move || {
            let Ok(conn) = rustls::ServerConnection::new(tls) else { return };
            let mut stream = rustls::StreamOwned::new(conn, stream);
            let _ = handle(&mut stream, "", &gate, &app);
        });
    }
    Ok(())
}