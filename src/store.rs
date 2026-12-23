//! All persistent state lives under %APPDATA%\cs2afk\ (Windows) or
//! ~/Library/Application Support/cs2afk\ (dev host):
//!   config.toml, devices.json, identity/{cert.pem,key.pem}, events.jsonl,
//!   template.png. The TLS identity is persistent so the phone trusts once at
//!   enroll instead of per-start TOFU (Python v2 regenerated it every start).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest;

use crate::config::Config;
use crate::json;

pub struct Store {
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub name: String,
    pub token_hash: String, // hex sha256 of the bearer token
    pub enrolled_at: u64,
    pub last_seen: u64,
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub cert_pem: String,
    pub key_pem: String,
    pub cert_der: Vec<u8>,
    pub fingerprint: String, // SHA-256, colon-separated uppercase hex
}

impl Store {
    pub fn new() -> Self {
        Self { dir: app_dir() }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }
    pub fn devices_path(&self) -> PathBuf {
        self.dir.join("devices.json")
    }
    pub fn identity_dir(&self) -> PathBuf {
        self.dir.join("identity")
    }
    pub fn events_path(&self) -> PathBuf {
        self.dir.join("events.jsonl")
    }
    pub fn template_path(&self) -> PathBuf {
        self.dir.join("template.png")
    }

    pub fn load_config(&self) -> Config {
        Config::load(&self.config_path())
    }

    pub fn load_devices(&self) -> Vec<Device> {
        let Ok(text) = fs::read_to_string(self.devices_path()) else {
            return Vec::new();
        };
        let Ok(json::Value::Obj(items)) = json::parse(&text) else {
            return Vec::new();
        };
        let Some(json::Value::Arr(list)) = items.iter().find(|(k, _)| k == "devices").map(|(_, v)| v.clone()) else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|v| {
                let name = v.get("name")?.as_str()?.to_string();
                let token_hash = v.get("token_hash")?.as_str()?.to_string();
                let enrolled_at = v.get("enrolled_at")?.as_i64()? as u64;
                let last_seen = v.get("last_seen").and_then(|v| v.as_i64()).unwrap_or(0) as u64;
                Some(Device { name, token_hash, enrolled_at, last_seen })
            })
            .collect()
    }

    pub fn save_devices(&self, devices: &[Device]) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut out = String::from("{\"devices\":[");
        for (i, d) in devices.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"name\":{},\"token_hash\":{},\"enrolled_at\":{},\"last_seen\":{}}}",
                json::esc(&d.name),
                json::esc(&d.token_hash),
                d.enrolled_at,
                d.last_seen
            ));
        }
        out.push_str("]}\n");
        fs::write(self.devices_path(), out)
    }

    /// Append one audit event to events.jsonl; rotate at 1 MB, keep 5 files.
    pub fn append_event(&self, kind: &str, detail: &str) {
        let path = self.events_path();
        let _ = fs::create_dir_all(&self.dir);
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() >= 1_000_000 {
                rotate_events(&path);
            }
        }
        let now = now_unix();
        let line = format!(
            "{{\"ts\":{},\"event\":{},\"detail\":{}}}\n",
            now,
            json::esc(kind),
            json::esc(detail)
        );
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// Load or create the persistent TLS identity (P-256 self-signed, SANs for
    /// localhost/127.0.0.1/LAN IPs). PEM on disk; fingerprint = SHA-256 of DER.
    pub fn load_or_create_identity(&self, extra_sans: &[String]) -> Result<Identity, String> {
        let dir = self.identity_dir();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        if let (Ok(cert_pem), Ok(key_pem)) = (fs::read_to_string(&cert_path), fs::read_to_string(&key_path)) {
            // Reuse existing identity; parse DER back out for fingerprinting.
            if let Some(der) = pem_to_der(&cert_pem, "CERTIFICATE") {
                return Ok(Identity {
                    cert_pem,
                    key_pem,
                    fingerprint: fingerprint_der(&der),
                    cert_der: der,
                });
            }
        }
        let mut sans: Vec<String> = vec!["localhost".into(), "127.0.0.1".into()];
        for s in extra_sans {
            if !sans.contains(s) {
                sans.push(s.clone());
            }
        }
        let certified = rcgen::generate_simple_self_signed(sans.clone())
            .map_err(|e| format!("TLS identity generation failed: {e}"))?;
        let cert_pem = certified.cert.pem();
        let key_pem = certified.key_pair.serialize_pem();
        let cert_der = certified.cert.der().to_vec();
        let fingerprint = fingerprint_der(&cert_der);
        fs::create_dir_all(&dir).map_err(|e| format!("identity dir: {e}"))?;
        fs::write(&cert_path, &cert_pem).map_err(|e| format!("cert.pem: {e}"))?;
        fs::write(&key_path, &key_pem).map_err(|e| format!("key.pem: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }
        Ok(Identity { cert_pem, key_pem, cert_der, fingerprint })
    }

    pub fn wipe_identity(&self) {
        let _ = fs::remove_dir_all(self.identity_dir());
        let _ = fs::remove_file(self.devices_path());
    }
}

pub fn fingerprint_der(der: &[u8]) -> String {
    let d = digest::digest(&digest::SHA256, der);
    d.as_ref()
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(":")
}

fn pem_to_der(pem: &str, label: &str) -> Option<Vec<u8>> {
    use base64_decode::B64;
    let mut body = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        if line.starts_with("-----BEGIN") {
            in_block = true;
            continue;
        }
        if line.starts_with("-----END") {
            in_block = false;
            continue;
        }
        if in_block {
            body.push_str(line.trim());
        }
    }
    let _ = label;
    B64::decode(body.as_bytes()).ok()
}

mod base64_decode {
    pub struct B64;
    impl B64 {
        pub fn decode(input: &[u8]) -> Result<Vec<u8>, ()> {
            let mut out = Vec::with_capacity(input.len() / 4 * 3);
            let mut buf: u32 = 0;
            let mut bits = 0;
            for &c in input {
                if c == b'=' {
                    break;
                }
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => continue,
                };
                buf = (buf << 6) | v as u32;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((buf >> bits) as u8);
                }
            }
            Ok(out)
        }
    }
}

fn rotate_events(path: &Path) {
    // events.3.jsonl <- events.2.jsonl <- events.1.jsonl <- events.jsonl; keep 5.
    let parent = path.parent().unwrap_or(Path::new("."));
    let stem = path.file_stem().unwrap_or(std::ffi::OsStr::new("events")).to_string_lossy().to_string();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_else(|| ".jsonl".into());
    for i in (2..4).rev() {
        let from = parent.join(format!("{}{}.{}", stem, format!(".{}", i - 1), ext));
        let to = parent.join(format!("{}{}.{}", stem, format!(".{}", i), ext));
        let _ = fs::rename(&from, &to);
    }
    let _ = fs::rename(parent.join(format!("{}{}", stem, ext)), parent.join(format!("{}.1{}", stem, ext)));
}

pub fn app_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("cs2afk");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join("Library/Application Support/cs2afk");
    }
    PathBuf::from(".cs2afk")
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_persistent_and_fingerprint_stable() {
        let dir = std::env::temp_dir().join("cs2afk-store-test");
        let _ = fs::remove_dir_all(&dir);
        let store = Store { dir: dir.clone() };
        let a = store.load_or_create_identity(&[]).unwrap();
        let b = store.load_or_create_identity(&[]).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert!(a.fingerprint.matches(':').count() >= 31);
        assert!(a.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(a.key_pem.contains("PRIVATE KEY"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn devices_roundtrip() {
        let dir = std::env::temp_dir().join("cs2afk-devices-test");
        let _ = fs::remove_dir_all(&dir);
        let store = Store { dir: dir.clone() };
        let devs = vec![Device {
            name: "Pixel".into(),
            token_hash: "ab12".into(),
            enrolled_at: 1,
            last_seen: 2,
        }];
        store.save_devices(&devs).unwrap();
        let loaded = store.load_devices();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Pixel");
        assert_eq!(loaded[0].token_hash, "ab12");
        let _ = fs::remove_dir_all(&dir);
    }
}